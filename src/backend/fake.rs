//! In-memory backend used by the engine and protocol tests.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use super::{
    ActionKind, AppInfo, Backend, BackendError, BackendResult, Check, Children, InputGuard,
    Interruption, NodeInfo, ReadOpts, Screenshot, States, ValueArg, ValueRead, WindowInfo,
};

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
}
