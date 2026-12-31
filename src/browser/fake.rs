//! A model of a web page that answers the extension's requests, for tests of
//! everything on this side of the relay.

use std::collections::VecDeque;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

use super::ax::{canonical_role, Tri};
use super::client::{Relay, RelayError, RelayEvent};
use super::frame::{read_json, MAX_NATIVE_FRAME};
use super::hub::Hub;
use super::protocol::{RemoteError, PROTOCOL_VERSION};
use crate::tools::base64_encode;

/// Base64 text of a picture per message.
const SHOT_PART: usize = 1000;

/// The tab the page lives in.
pub const TAB: i64 = 5;

#[derive(Clone)]
pub struct PageNode {
    pub backend: i64,
    parent: Option<usize>,
    role: &'static str,
    pub name: String,
    pub value: Option<String>,
    pub pressed: Option<Tri>,
    pub checked: Option<Tri>,
    pub disabled: bool,
    secure: bool,
    dom_id: &'static str,
}

pub fn node(
    backend: i64,
    parent: Option<usize>,
    role: &'static str,
    name: &str,
    dom_id: &'static str,
) -> PageNode {
    PageNode {
        backend,
        parent,
        role,
        name: name.to_string(),
        value: None,
        pressed: None,
        checked: None,
        disabled: false,
        secure: false,
        dom_id,
    }
}

impl PageNode {
    fn to_json(&self, with_parent: bool) -> Value {
        let mut v = json!({"backend": self.backend, "role": self.role, "name": &self.name});
        if with_parent {
            v["parent"] = json!(self.parent);
        }
        if let Some(value) = &self.value {
            v["value"] = json!(value);
        }
        let tri = |t: Tri| match t {
            Tri::On => "true",
            Tri::Off => "false",
            Tri::Mixed => "mixed",
        };
        if let Some(p) = self.pressed {
            v["pressed"] = json!(tri(p));
        }
        if let Some(c) = self.checked {
            v["checked"] = json!(tri(c));
        }
        if self.disabled {
            v["disabled"] = json!(true);
        }
        if self.secure {
            v["secure"] = json!(true);
            // A careless extension would send the masked value; the server must not show it.
            v["value"] = json!("•••••••");
        }
        v
    }
}

/// The fixture page of the live checks, as an in-memory model.
pub struct FakePage {
    pub tab: i64,
    pub url: String,
    pub nodes: Vec<PageNode>,
    /// One entry per request: `snapshot`, `read:<backend>`, `act:<op>:<backend or ->`, ...
    pub log: Vec<String>,
    pub events: VecDeque<RelayEvent>,
    /// Send this event once this many `act` requests were handled.
    pub detach_after_acts: Option<(usize, String)>,
    /// Redraw the page when the next `act` arrives, so that its target is gone.
    pub redraw_on_next_act: bool,
    /// Called when an `act` arrives.
    pub on_act: Option<Box<dyn FnMut() + Send>>,
    /// What an `act` that was carried out sets off on the page.
    pub after_act: Option<fn(&mut FakePage)>,
    /// What happens on the page before each `snapshot`.
    pub on_snapshot: Option<fn(&mut FakePage)>,
    /// Answer every `snapshot` with this error.
    pub snapshot_error: Option<RemoteError>,
    /// Answer every `act` with this error.
    pub act_error: Option<RemoteError>,
    /// `read` requests after which "제거 결과" turns pressed on its own.
    pub press_after_reads: Option<usize>,
    /// Tabs besides this one, as `tabs` lists them.
    pub other_tabs: Vec<Value>,
    /// How Chrome spells the URL that is opened next, when not as it was given.
    pub canonical: Option<&'static str>,
    /// What happens to a page once its address opens.
    pub after_open: Option<fn(&mut FakePage)>,
    pub own: Option<bool>,
    pub closed: bool,
    pub close_error: Option<RemoteError>,
    /// Answers to `tabs` that still call the page loading.
    pub loading: usize,
    /// An extension from before `open` and `screenshot`.
    pub old: bool,
    /// What `screenshot` answers: the PNG, and the fields around it.
    pub shot: (Vec<u8>, Value),
    pub reads: usize,
    pub acts: usize,
}

pub fn page() -> FakePage {
    let mut nodes = vec![
        node(1, None, "RootWebArea", "Media tester", ""),
        node(2, Some(0), "button", "이미지·영상 열기", "open"),
        node(3, Some(0), "status", "", "status"),
        node(4, Some(2), "StaticText", "열린 파일 없음", ""),
        node(5, Some(0), "group", "미리보기 모드", ""),
        node(6, Some(4), "button", "원본", "m-orig"),
        node(7, Some(4), "button", "제거 결과", "m-removed"),
        node(8, Some(0), "spinbutton", "재생 시각(초)", "t"),
        node(9, Some(0), "textbox", "비밀번호", "pw"),
        node(10, Some(0), "button", "비활성 버튼", "dis"),
        node(11, Some(0), "checkbox", "자동 재생", "auto"),
    ];
    nodes[5].pressed = Some(Tri::On);
    nodes[6].pressed = Some(Tri::Off);
    nodes[7].value = Some("0".into());
    nodes[8].secure = true;
    nodes[9].disabled = true;
    nodes[10].checked = Some(Tri::Off);
    FakePage {
        tab: TAB,
        url: "http://127.0.0.1:8765/".into(),
        nodes,
        log: Vec::new(),
        events: VecDeque::new(),
        detach_after_acts: None,
        redraw_on_next_act: false,
        on_act: None,
        after_act: None,
        on_snapshot: None,
        snapshot_error: None,
        act_error: None,
        press_after_reads: None,
        other_tabs: Vec::new(),
        canonical: None,
        after_open: None,
        own: Some(false),
        closed: false,
        close_error: None,
        loading: 0,
        old: false,
        shot: (Vec::new(), json!({})),
        reads: 0,
        acts: 0,
    }
}

impl FakePage {
    pub fn by_backend(&mut self, backend: i64) -> Option<&mut PageNode> {
        self.nodes.iter_mut().find(|n| n.backend == backend)
    }

    pub fn named(&mut self, name: &str) -> &mut PageNode {
        self.nodes
            .iter_mut()
            .find(|n| n.name == name)
            .expect("a node with that name")
    }

    /// How many requests of the log start with `prefix`.
    pub fn count(&self, prefix: &str) -> usize {
        self.log.iter().filter(|l| l.starts_with(prefix)).count()
    }

    pub fn redraw(&mut self) {
        for n in &mut self.nodes {
            n.backend += 1000;
        }
    }

    fn stale(backend: i64) -> RemoteError {
        RemoteError::new("stale_node", format!("no node {backend}"))
    }

    fn act(&mut self, params: &Value) -> Result<Value, RemoteError> {
        let op = params["op"].as_str().unwrap_or("?").to_string();
        let backend = params.get("backend").and_then(Value::as_i64);
        self.log.push(format!(
            "act:{op}:{}",
            backend.map_or("-".into(), |b| b.to_string())
        ));
        self.acts += 1;
        if let Some(on_act) = &mut self.on_act {
            on_act();
        }
        if self.redraw_on_next_act {
            self.redraw_on_next_act = false;
            self.redraw();
            return Err(Self::stale(backend.unwrap_or(-1)));
        }
        if let Some(e) = &self.act_error {
            return Err(e.clone());
        }
        let Some(backend) = backend else {
            return Ok(json!({}));
        };
        let identity = params.get("identity").cloned();
        let Some(n) = self.by_backend(backend) else {
            return Err(Self::stale(backend));
        };
        if let Some(id) = identity {
            let role = canonical_role(n.role);
            let same_name = id["name"].as_str().unwrap_or("") == n.name.as_str();
            if id["role"].as_str() != Some(role.as_str()) || !same_name {
                let mut e = RemoteError::new("stale_ref", "identity changed");
                e.detail = Some(json!({"role": role, "name": &n.name}));
                return Err(e);
            }
        }
        if n.disabled {
            return Err(RemoteError::new("disabled", "disabled"));
        }
        if n.secure && matches!(op.as_str(), "fill" | "type") {
            return Err(RemoteError::new("secure_field", "the element is a password field"));
        }
        match op.as_str() {
            "click" => {
                if let Some(p) = n.pressed {
                    n.pressed = Some(if p == Tri::On { Tri::Off } else { Tri::On });
                }
                if let Some(c) = n.checked {
                    n.checked = Some(if c == Tri::On { Tri::Off } else { Tri::On });
                }
            }
            "fill" => n.value = params["value"].as_str().map(str::to_string),
            "type" => {
                let typed = params["text"].as_str().unwrap_or("");
                n.value = Some(format!("{}{typed}", n.value.as_deref().unwrap_or("")));
            }
            "setFiles" => {
                let file = params["files"][0].as_str().unwrap_or("");
                let base = file.rsplit('/').next().unwrap_or(file).to_string();
                if let Some(status) = self.nodes.iter_mut().find(|n| n.role == "StaticText") {
                    status.name = format!("열린 파일: {base}");
                }
            }
            _ => {}
        }
        Ok(json!({}))
    }

    fn tab_entry(&self) -> Value {
        let mut entry = json!({
            "tab": self.tab, "window": 1, "title": "Media tester",
            "url": self.url, "active": self.tab == TAB, "loading": self.loading > 0
        });
        if let Some(own) = self.own {
            entry["own"] = json!(own);
        }
        entry
    }

    /// Answers a request the way the extension does.
    pub fn handle(&mut self, method: &str, params: &Value) -> Result<Value, RemoteError> {
        if self.old && matches!(method, "open" | "screenshot") || self.own.is_none() && matches!(method, "navigate" | "close") {
            return Err(RemoteError::new("unknown_method", method));
        }
        if !matches!(method, "tabs" | "open") {
            assert_eq!(params["tab"], self.tab, "every request names the tab");
        }
        match method {
            "tabs" => {
                let mut tabs = Vec::new();
                if !self.closed {
                    tabs.push(self.tab_entry());
                    self.loading = self.loading.saturating_sub(1);
                }
                tabs.extend(self.other_tabs.iter().cloned());
                let mut answer = json!({ "tabs": tabs });
                if self.own.is_some() {
                    answer["ownership"] = json!(true);
                }
                Ok(answer)
            }
            "open" | "navigate" => {
                if method == "navigate" && self.own != Some(true) {
                    return Err(RemoteError::new("not_own_tab", "not opened by the extension"));
                }
                let url = params["url"].as_str().unwrap();
                self.log.push(format!("{method}:{url}"));
                if let Some(exact) = self.canonical.filter(|c| *c != url) {
                    let mut e = RemoteError::new("not_canonical", "spelled differently");
                    e.detail = Some(json!({ "url": exact }));
                    return Err(e);
                }
                if method == "open" {
                    if !self.closed {
                        self.other_tabs.push(self.tab_entry());
                    }
                    self.tab += 100;
                    self.own = self.own.map(|_| true);
                    self.closed = false;
                }
                self.url = url.to_string();
                if let Some(happen) = self.after_open {
                    happen(self);
                }
                Ok(json!({ "tab": self.tab }))
            }
            "close" => {
                self.log.push("close".into());
                if self.own != Some(true) {
                    return Err(RemoteError::new("not_own_tab", "not opened by the extension"));
                }
                if let Some(error) = &self.close_error {
                    return Err(error.clone());
                }
                self.closed = true;
                Ok(json!({}))
            }
            "screenshot" => {
                self.log.push(format!("screenshot:{params}"));
                let data = base64_encode(&self.shot.0);
                let mut answer = self.shot.1.clone();
                if answer.get("urls").is_none() {
                    answer["urls"] = json!([self.url, self.url]);
                }
                answer["length"] = json!(data.len());
                answer["data"] = json!(&data[..data.len().min(SHOT_PART)]);
                Ok(answer)
            }
            "screenshotPart" => {
                self.log.push("part".into());
                let from = params["from"].as_u64().unwrap() as usize;
                let data = base64_encode(&self.shot.0);
                Ok(json!({ "data": &data[from..data.len().min(from + SHOT_PART)] }))
            }
            "attach" | "release" => {
                self.log.push(method.to_string());
                Ok(json!({}))
            }
            "snapshot" => {
                self.log.push("snapshot".into());
                if let Some(happen) = self.on_snapshot {
                    happen(self);
                }
                if let Some(e) = &self.snapshot_error {
                    return Err(e.clone());
                }
                let nodes: Vec<Value> = self.nodes.iter().map(|n| n.to_json(true)).collect();
                Ok(json!({"url": self.url, "title": "Media tester", "nodes": nodes}))
            }
            "read" => {
                let backend = params["backend"].as_i64().unwrap();
                self.log.push(format!("read:{backend}"));
                self.reads += 1;
                if self.press_after_reads.is_some_and(|n| self.reads > n) {
                    self.named("제거 결과").pressed = Some(Tri::On);
                }
                match self.by_backend(backend) {
                    Some(n) => Ok(json!({"node": n.to_json(false)})),
                    None => Err(Self::stale(backend)),
                }
            }
            "query" => {
                let selector = params["selector"].as_str().unwrap().to_string();
                self.log.push(format!("query:{selector}"));
                let wanted = selector.trim_start_matches('#').to_string();
                let matches: Vec<Value> = self
                    .nodes
                    .iter()
                    .filter(|n| {
                        if selector == ".any-button" {
                            n.role == "button"
                        } else {
                            n.dom_id == wanted
                        }
                    })
                    .map(|n| n.to_json(false))
                    .collect();
                Ok(json!({"count": matches.len(), "matches": matches}))
            }
            "act" => {
                let result = self.act(params);
                if let (Ok(_), Some(happen)) = (&result, self.after_act) {
                    happen(self);
                }
                if self
                    .detach_after_acts
                    .as_ref()
                    .is_some_and(|(n, _)| self.acts >= *n)
                {
                    let (_, reason) = self.detach_after_acts.take().unwrap();
                    self.events
                        .push_back(RelayEvent::Detached { tab: self.tab, reason });
                }
                result
            }
            other => Err(RemoteError::new("unknown_method", other)),
        }
    }
}

impl Relay for FakePage {
    fn call(
        &mut self,
        method: &str,
        params: Value,
        _timeout: Duration,
    ) -> Result<Value, RelayError> {
        self.handle(method, &params).map_err(RelayError::Remote)
    }

    fn poll_event(&mut self) -> Option<RelayEvent> {
        self.events.pop_front()
    }
}

/// An extension that serves `page`: it greets the hub and answers what the hub
/// sends over `extension_end`, the other end of the pipe the hub was built on.
pub fn serve_extension(hub: &Arc<Hub>, mut extension_end: UnixStream, page: &Arc<Mutex<FakePage>>) {
    hub.on_extension_message(json!({
        "event": "hello", "protocol": PROTOCOL_VERSION, "version": "test", "browser": "Chrome/test"
    }));
    let hub = Arc::clone(hub);
    let page = Arc::clone(page);
    thread::spawn(move || {
        while let Ok(Some(request)) = read_json(&mut extension_end, MAX_NATIVE_FRAME) {
            let method = request["method"].as_str().unwrap_or("").to_string();
            let (answer, events) = {
                let mut page = page.lock().unwrap();
                let answer = page.handle(&method, &request["params"]);
                (answer, std::mem::take(&mut page.events))
            };
            let reply = match answer {
                Ok(result) => json!({"id": request["id"], "result": result}),
                Err(e) => json!({"id": request["id"], "error": e.to_json()}),
            };
            hub.on_extension_message(reply);
            for RelayEvent::Detached { tab, reason } in events {
                hub.on_extension_message(
                    json!({"event": "detached", "tab": tab, "reason": reason}),
                );
            }
        }
    });
}
