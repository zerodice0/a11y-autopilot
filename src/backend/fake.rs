//! In-memory backend used by the engine and protocol tests.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::{
    ActionKind, AppInfo, Backend, BackendError, BackendResult, Check, Children, InputGuard,
    Interruption, NodeInfo, ReadOpts, Rect, Screenshot, States, Takeover, TakeoverError,
    TakeoverErrorKind, ValueArg, ValueRead, WindowInfo,
};
use crate::keys::KeyCombo;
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
    pub secure: bool,
    pub actions: Vec<String>,
    pub children: Vec<usize>,
    /// The element no longer exists: every access reports it as stale.
    pub dead: bool,
    /// Where the element is on the screen; `None` for an element that is not shown.
    pub frame: Option<Rect>,
}

/// Called with each synthetic input as it is sent.
pub type InputHook = Box<dyn FnMut(&str) + Send>;

/// Scripted conditions and records of the fake takeover.
pub struct FakeTakeover {
    /// `takeover_support` fails with this message.
    pub unavailable: Option<String>,
    /// Showing the banner fails with this message.
    pub banner_error: Option<String>,
    /// The system reports secure input.
    pub secure_input: bool,
    /// Secure input turns on once this many inputs have been sent.
    pub secure_input_after: Option<usize>,
    /// The focused element is a password field.
    pub focused_secure: bool,
    /// Another app is in front of the target app.
    pub frontmost_other: bool,
    /// The screens, in screen points.
    pub screens: Vec<Rect>,
    /// While the takeover ends, the fake tries to take this lock and notes
    /// whether somebody held it.
    pub lock_probe: Option<PathBuf>,

    /// Lifecycle: `banner:start`, `activate:<app>`, `banner:stop`,
    /// `restore:front`, `restore:cursor`.
    pub events: Vec<String>,
    /// Synthetic input that was sent: `click:<x>,<y>`, `key:<combo>`, `type:<text>`.
    pub inputs: Vec<String>,
    /// Whether the input lock was held when the takeover ended (needs `lock_probe`).
    pub lock_held_at_end: Option<bool>,
    /// Called with each input as it is sent.
    pub on_input: Option<InputHook>,
}

impl Default for FakeTakeover {
    fn default() -> Self {
        Self {
            unavailable: None,
            banner_error: None,
            secure_input: false,
            secure_input_after: None,
            focused_secure: false,
            frontmost_other: false,
            screens: vec![Rect::new(0.0, 0.0, 1000.0, 800.0)],
            lock_probe: None,
            events: Vec::new(),
            inputs: Vec::new(),
            lock_held_at_end: None,
            on_input: None,
        }
    }
}

impl FakeTakeover {
    pub fn count(&self, event: &str) -> usize {
        self.events.iter().filter(|e| e.as_str() == event).count()
    }
}

type Hook = Box<dyn FnMut(&mut FakeState, usize, &str) + Send>;

#[derive(Default)]
pub struct FakeState {
    pub nodes: Vec<FakeNode>,
    /// Apps with the node indices of their windows.
    pub apps: Vec<(AppInfo, Vec<usize>)>,
    /// One entry per action sent: `press:<node>`, `perform:<node>:<name>`,
    /// `set:<node>:<value>`, `insert:<node>:<text>`, `focus:<node>`.
    pub log: Vec<String>,
    pub children_calls: usize,
    pub reads: usize,
    /// Return the stored value of secure nodes (a misbehaving backend).
    pub leak_secure_values: bool,
    /// Time every `read` takes (a slow app).
    pub read_delay: std::time::Duration,
    pub takeover: FakeTakeover,
    hook: Option<Hook>,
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
}

/// Polls of the guard needed before it reports an interruption.
#[derive(Clone, Copy, Debug)]
pub struct GuardScript {
    pub after_polls: usize,
    pub interruption: Interruption,
}

pub struct FakeBackend {
    pub state: Arc<Mutex<FakeState>>,
    guard: Mutex<Option<GuardScript>>,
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
            guard: Mutex::new(None),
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

struct FakeTakeoverSession {
    state: Arc<Mutex<FakeState>>,
    ended: bool,
}

impl FakeTakeoverSession {
    /// The checks every input makes first, as the real backends do.
    fn check(&self, keyboard: bool) -> Result<(), TakeoverError> {
        let s = self.state.lock().unwrap();
        let t = &s.takeover;
        if t.secure_input {
            return Err(TakeoverError::new(
                TakeoverErrorKind::SecureInput,
                "secure input is on",
            ));
        }
        if t.frontmost_other {
            return Err(TakeoverError::new(
                TakeoverErrorKind::FocusLost,
                "another app is in front",
            ));
        }
        if keyboard && t.focused_secure {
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
        s.takeover.inputs.push(input);
        if s.takeover.secure_input_after == Some(s.takeover.inputs.len()) {
            s.takeover.secure_input = true;
        }
    }
}

impl Takeover for FakeTakeoverSession {
    fn click(&mut self, x: f64, y: f64) -> Result<(), TakeoverError> {
        self.check(false)?;
        let on_screen = self
            .state
            .lock()
            .unwrap()
            .takeover
            .screens
            .iter()
            .any(|screen| screen.contains(x, y));
        if !on_screen {
            return Err(TakeoverError::new(
                TakeoverErrorKind::Offscreen,
                "the point is not on any screen",
            ));
        }
        self.record(format!("click:{x},{y}"));
        Ok(())
    }

    fn key(&mut self, combo: &KeyCombo) -> Result<(), TakeoverError> {
        self.check(true)?;
        self.record(format!("key:{combo}"));
        Ok(())
    }

    fn type_text(&mut self, text: &str) -> Result<(), TakeoverError> {
        self.check(true)?;
        self.record(format!("type:{text}"));
        Ok(())
    }

    fn end(&mut self) -> Vec<String> {
        if self.ended {
            return Vec::new();
        }
        self.ended = true;
        let mut s = self.state.lock().unwrap();
        s.takeover.events.push("banner:stop".into());
        s.takeover.events.push("restore:front".into());
        s.takeover.events.push("restore:cursor".into());
        if let Some(path) = s.takeover.lock_probe.clone() {
            let held = InputLock::new(path)
                .acquire(Duration::ZERO, || false)
                .is_err();
            s.takeover.lock_held_at_end = Some(held);
        }
        Vec::new()
    }
}

impl Drop for FakeTakeoverSession {
    fn drop(&mut self) {
        self.end();
    }
}

struct FakeGuard {
    polls: AtomicUsize,
    script: Option<GuardScript>,
}

impl InputGuard for FakeGuard {
    fn poll(&mut self) -> Option<Interruption> {
        let n = self.polls.fetch_add(1, Ordering::SeqCst) + 1;
        match self.script {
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

    fn apps(&self) -> BackendResult<Vec<AppInfo>> {
        Ok(self.with(|s| s.apps.iter().map(|(a, _)| a.clone()).collect()))
    }

    fn windows(&self, app: &AppInfo) -> BackendResult<Vec<WindowInfo<FakeEl>>> {
        Ok(self.with(|s| {
            s.apps
                .iter()
                .filter(|(a, _)| a.pid == app.pid)
                .flat_map(|(a, wins)| {
                    wins.iter().map(|&w| WindowInfo {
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
        let mut s = self.state.lock().unwrap();
        s.reads += 1;
        let leak = s.leak_secure_values;
        let node = s
            .nodes
            .get(el.0)
            .ok_or_else(|| BackendError::stale("no such node"))?;
        if node.dead {
            return Err(BackendError::stale("dead node"));
        }
        let value = if opts.value == ValueRead::Skip || (node.secure && !leak) {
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
        })
    }

    fn children(&self, el: &FakeEl, limit: usize) -> BackendResult<Children<FakeEl>> {
        let mut s = self.state.lock().unwrap();
        s.children_calls += 1;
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

    fn insert_text(&self, el: &FakeEl, text: &str) -> BackendResult<()> {
        self.act(el, format!("insert:{}:{text}", el.0), "inserttext")?;
        self.with(|s| {
            let v = s.nodes[el.0].value.get_or_insert_with(String::new);
            v.push_str(text);
        });
        Ok(())
    }

    fn focus(&self, el: &FakeEl) -> BackendResult<()> {
        self.act(el, format!("focus:{}", el.0), "focus")?;
        self.with(|s| s.nodes[el.0].focused = true);
        Ok(())
    }

    fn screenshot(&self, _window: &WindowInfo<FakeEl>) -> BackendResult<Screenshot> {
        Ok(Screenshot {
            png: vec![0x89, b'P', b'N', b'G'],
            note: None,
        })
    }

    fn input_guard(&self, _app: &AppInfo) -> Box<dyn InputGuard> {
        Box::new(FakeGuard {
            polls: AtomicUsize::new(0),
            script: *self.guard.lock().unwrap(),
        })
    }

    fn takeover_support(&self) -> Result<(), TakeoverError> {
        match self.with(|s| s.takeover.unavailable.clone()) {
            Some(message) => Err(TakeoverError::unavailable(message)),
            None => Ok(()),
        }
    }

    fn frame(&self, el: &FakeEl) -> BackendResult<Option<Rect>> {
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

    fn begin_takeover(
        &self,
        window: &WindowInfo<FakeEl>,
    ) -> Result<Box<dyn Takeover>, TakeoverError> {
        let mut s = self.state.lock().unwrap();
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
        s.takeover
            .events
            .push(format!("activate:{}", window.app.name));
        Ok(Box::new(FakeTakeoverSession {
            state: Arc::clone(&self.state),
            ended: false,
        }))
    }
}
