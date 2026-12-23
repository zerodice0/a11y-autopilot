//! Model-facing descriptions and JSON Schema for the MCP tools.

use serde_json::{json, Value};

use crate::engine::plan::{MAX_TYPE_CHARS, MAX_WAIT_MS};

fn property(kind: &str, description: &str) -> Value {
    json!({ "type": kind, "description": description })
}

fn range(min: u64, max: u64, default: u64) -> Value {
    json!({ "type": "integer", "minimum": min, "maximum": max, "default": default })
}

fn object(properties: Value) -> Value {
    json!({ "type": "object", "properties": properties, "additionalProperties": false })
}

fn select_window(mut properties: Value, display: bool) -> Value {
    properties["window"] = property("string", "Window id (wN) from desktop_windows.");
    properties["app"] = property("string", "Select the app's only window without listing first. On ambiguity use a returned window id.");
    let mut selectors = vec![json!({"required":["window"]}), json!({"required":["app"]})];
    if display {
        properties["display"] = property(
            "string",
            "Display id from desktop_info, or active (focused window's display, else primary).",
        );
        selectors.push(json!({"required":["display"]}));
    }
    let mut schema = object(properties);
    schema["oneOf"] = json!(selectors);
    schema
}

fn menu_path() -> Value {
    json!({ "type": "array", "minItems": 1, "items": {"type":"string", "minLength":1}, "description": "Menu labels from outermost to innermost. Exact case wins; trailing … or ... is ignored." })
}

fn frame_schema(region: bool) -> Value {
    let mut properties = json!({
        "x": {"type":"number"}, "y":{"type":"number"},
        "frame": property("string", "Screenshot frame id (fN); omit for the last whole screenshot of this target."),
    });
    let mut required = vec!["x", "y"];
    if region {
        properties["width"] = json!({"type":"number", "exclusiveMinimum":0});
        properties["height"] = json!({"type":"number", "exclusiveMinimum":0});
        required.extend(["width", "height"]);
    }
    let mut schema = object(properties);
    schema["required"] = json!(required);
    schema
}

fn ref_(name: &str) -> Value {
    json!({"$ref":format!("#/$defs/{name}")})
}

fn key(name: &str) -> Value {
    json!({"required":[name]})
}

fn required_any(fields: &[&str]) -> Value {
    json!({"anyOf": fields.iter().map(|s| key(s)).collect::<Vec<_>>()})
}

const FLAT_TARGET: &[&str] = &["ref", "role", "name", "contains", "nth"];

fn step(op: &str, description: &str, required: &[&str], rules: &[Value]) -> Value {
    let mut required = required.to_vec();
    required.push("op");
    let (target, fields): (bool, &[&str]) = match op {
        "press" => (true, &["menu", "background", "takeover"]),
        "perform" => (true, &["action", "menu", "background", "takeover"]),
        "focus" => (true, &[]),
        "setValue" => (true, &["value"]),
        "insertText" => (true, &["text", "at"]),
        "selectText" => (
            true,
            &["text", "prefix", "suffix", "start", "end", "all", "place"],
        ),
        "wait" => (false, &["ms", "until", "timeoutMs"]),
        "click" => (
            true,
            &[
                "at",
                "button",
                "count",
                "modifiers",
                "keys",
                "holdMs",
                "menu",
                "background",
                "takeover",
            ],
        ),
        "move" => (true, &["at", "background", "takeover"]),
        "drag" => (
            false,
            &[
                "path",
                "from",
                "to",
                "button",
                "modifiers",
                "keys",
                "durationMs",
                "background",
                "takeover",
            ],
        ),
        "scroll" => (
            true,
            &["at", "dx", "dy", "modifiers", "background", "takeover"],
        ),
        "key" => (true, &["key", "holdMs", "background", "takeover"]),
        "type" => (true, &["text", "background", "takeover"]),
        "activate" => (false, &["takeover"]),
        "menu" => (false, &["path"]),
        "window" => (false, &["title", "app", "timeoutMs"]),
        "read" => (true, &["as"]),
        _ => unreachable!("step schema for {op}"),
    };
    let mut allowed = vec!["op"];
    allowed.extend_from_slice(fields);
    if target {
        allowed.push("target");
        allowed.extend_from_slice(FLAT_TARGET);
    }
    let mut schema = json!({
        "description":description, "properties":{"op":{"const":op}},
        "required":required, "propertyNames":{"enum":allowed},
    });
    if !rules.is_empty() {
        schema["allOf"] = json!(rules);
    }
    schema
}

fn run_schema() -> Value {
    let mut target_properties = json!({
        "ref": property("string", "Element reference eN."),
        "role": property("string", "Normalized or native accessibility role."),
        "name": property("string", "Exact accessible name."),
        "contains": property("string", "Case-insensitive part of the name."),
        "value": property("string", "Exact element value."),
        "nth": {"type":"integer", "minimum":0, "description":"0-based choice in document order. Omit to require one match."},
    });
    let query = required_any(&["role", "name", "contains", "value", "nth"]);
    let flat = required_any(&FLAT_TARGET[1..]);
    let selector = json!({"oneOf":[key("target"), key("ref"), flat]});
    let any_target = required_any(&["target", "ref", "role", "name", "contains", "nth"]);
    let point_or_target = json!({"oneOf":[{"required":["at"],"not":any_target}, {"allOf":[selector,{"not":key("at")}]}]});
    let optional_target = json!({"anyOf":[selector, {"not":any_target}]});
    let activate = json!({"required":["takeover"], "properties":{"takeover":{"const":true}}});
    let pointer_or_keyboard = json!({"anyOf":[
        {"required":["background"], "properties":{"background":{"const":true}}},
        activate,
    ]});
    let mut target = object(target_properties.clone());
    target["oneOf"] = json!([key("ref"), query]);
    let target_object = target;
    let target =
        json!({"anyOf":[{"type":"string", "description":"Element ref eN."}, target_object]});
    let path = menu_path();
    let scalar = json!({"type":["string","number","boolean"]});
    let ms = json!({"type":"integer","minimum":0,"maximum":MAX_WAIT_MS});
    let window_filter = json!({
        "type":"object", "properties": {
            "app":property("string", "Exact app name, id or process before partial match."),
            "title":property("string", "Case-insensitive part of the window title."),
        },
        "anyOf":[{"required":["app"]},{"required":["title"]}],
        "additionalProperties":false,
    });

    let mut condition = json!({
        "type":"object", "properties":{
            "target":ref_("target"), "equals":scalar, "value":scalar,
            "pattern":property("string", "Unanchored regular expression matched against the element value."),
            "state":{"enum":["checked","unchecked","selected","unselected","enabled","disabled","focused","unfocused","exists","gone"]},
            "window":window_filter,
        },
        "oneOf":[
            {"allOf":[selector, {"oneOf":[key("equals"),key("value"),key("pattern"),key("state")]}],"not":key("window")},
            {"required":["window","state"],"properties":{"state":{"enum":["exists","gone"]}},"not":required_any(&["target","ref","role","name","contains","equals","value","pattern","nth"])},
        ],
    });
    // The original plan also accepts selector fields directly on a step or condition.
    target_properties.as_object_mut().unwrap().remove("value");
    condition["properties"]
        .as_object_mut()
        .unwrap()
        .extend(target_properties.as_object().unwrap().clone());

    let modifiers = json!({"type":"array","items":{"type":"string"},"description":"Held modifiers (cmd, ctrl, alt, shift; aliases accepted)."});
    let keys = json!({"type":"array","items":{"type":"string"},"description":"Keys held during the pointer action, e.g. [\"space\"]."});
    let endpoint = json!({"oneOf":[ref_("point"),ref_("targetObject")]});
    let mut props = json!({
        "op":{"type":"string"}, "target":ref_("target"),
        "background":property("boolean", "Deliver only to the window, without moving the user's pointer or deliberately activating the app."),
        "takeover":property("boolean", "Allow real input with a banner. If both delivery flags are true, use takeover only when the background route refused before sending anything."),
        "action":property("string", "Named accessibility action (AX prefix optional), e.g. increment or showmenu."),
        "value":scalar,
        "at":{"anyOf":[ref_("point"),{"enum":["end","selection"]}]},
        "button":{"enum":["left","right","middle"],"default":"left"},
        "count":range(1,3,1), "holdMs":range(0,100_000,0),
        "modifiers":modifiers, "keys":keys,
        "key":property("string", "Key or chord, e.g. return, space, cmd+shift+g. Modifiers: cmd, ctrl, alt, shift."),
        "menu":path,
        "path":{"anyOf":[path,{"type":"array","minItems":2,"items":endpoint}]},
        "from":endpoint,"to":endpoint,
        "durationMs":{"type":"integer","minimum":0,"maximum":60000},
        "dx":property("number", "Horizontal scroll pixels; positive is right."),
        "dy":property("number", "Vertical scroll pixels; positive is down."),
        "text": {"type":"string"},
        "prefix": {"type":"string"}, "suffix": {"type":"string"},
        "start": {"type":"integer", "minimum":0}, "end": {"type":"integer", "minimum":0},
        "all": {"const":true}, "place": {"enum":["select","before","after"], "default":"select"},
        "ms":ms, "until":ref_("condition"),"timeoutMs":ms,
        "app":{"type":"string"}, "title":{"type":"string"},
        "as":property("string", "Name for the returned value in reads; defaults to the item id or <id>.<step> if already used."),
    });
    props
        .as_object_mut()
        .unwrap()
        .extend(target_properties.as_object().unwrap().clone());
    let at_point = json!({"properties":{"at":ref_("point")}});
    let menu_delivery = json!({"if":{"anyOf":[
        {"required":["background"],"properties":{"background":{"const":true}}},
        {"required":["takeover"],"properties":{"takeover":{"const":true}}},
    ]},"then":key("menu")});
    let mut steps = json!({
        "type":"object", "properties":props,
        "oneOf":[
            step("press", "Default accessibility action. With menu, press a command in the menu the action opens.", &[], &[selector.clone(), menu_delivery.clone()]),
            step("perform", "Named accessibility action; optionally select from the menu it opens.", &["action"], &[selector.clone(), menu_delivery]),
            step("setValue", "Set the accessibility value of a field, slider or checkbox.", &["value"], std::slice::from_ref(&selector)),
            step("insertText", "Insert without keyboard input, at end (default) or selection (replaces it).", &["text"], &[selector.clone(), json!({"properties":{"at":{"enum":["end","selection"]}}})]),
            step("selectText", "By text (prefix/suffix disambiguate), character range, or all; place can collapse the selection to a caret.", &[], &[selector.clone(), json!({"oneOf":[
                {"required":["text"],"properties":{"text":{"minLength":1}},"not":required_any(&["start","end","all"])},
                {"required":["start","end"],"not":required_any(&["text","prefix","suffix","all"])},
                {"required":["all"],"not":required_any(&["text","prefix","suffix","start","end"])},
            ]})]),
            step("focus", "Focus an element through accessibility.", &[], std::slice::from_ref(&selector)),
            step("wait", "Pause for ms, or poll until the condition holds, with timeoutMs (defaults to settleMs).", &[], &[required_any(&["ms","until"])]),
            step("click", "Click an element center or screenshot pixel. Hold requires count 1. With menu, choose from the opened menu (2 s to appear).", &[], &[point_or_target.clone(), at_point.clone(), pointer_or_keyboard.clone(), json!({"if":{"required":["holdMs"],"properties":{"holdMs":{"minimum":1}}},"then":{"properties":{"count":{"const":1}}}})]),
            step("move", "Move or hover at an element center or screenshot pixel.", &[], &[point_or_target.clone(), at_point.clone(), pointer_or_keyboard.clone()]),
            step("drag", "Drag from/to or along a path of at least two screenshot points or element targets.", &[], &[pointer_or_keyboard.clone(), json!({"oneOf":[{"required":["from","to"],"not":key("path")},{"required":["path"],"not":required_any(&["from","to"]),"properties":{"path":{"type":"array","minItems":2,"items":endpoint}}}]})]),
            step("scroll", "Scroll at an element or screenshot pixel; at least one nonzero delta.", &[], &[point_or_target, at_point, pointer_or_keyboard.clone(), json!({"anyOf":[{"required":["dx"],"properties":{"dx":{"not":{"const":0}}}},{"required":["dy"],"properties":{"dy":{"not":{"const":0}}}}]})]),
            step("key", "Press a chord. If target is given, focus it and verify focus first; otherwise use existing focus.", &["key"], &[pointer_or_keyboard.clone(), optional_target.clone()]),
            step("type", "Type Unicode text (newline and tab allowed). With a target, verify focus before typing.", &["text"], &[pointer_or_keyboard, optional_target, json!({"properties":{"text":{"minLength":1,"maxLength":MAX_TYPE_CHARS}}})]),
            step("activate", "Bring the window to the front and leave it there; requires takeover.", &[], &[activate]),
            step("menu", "Run a menu-bar command by path without opening the menus.", &["path"], &[json!({"properties":{"path":path}})]),
            step("window", "Wait for exactly one matching window and continue in it, including later items.", &[], &[required_any(&["title","app"])]),
            step("read", "Read an element's value into reads; secure fields are refused.", &[], &[selector]),
        ],
    });
    let ops = steps["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["properties"]["op"]["const"].clone())
        .collect();
    steps["properties"]["op"]["enum"] = Value::Array(ops);
    let mut schema = select_window(
        json!({
            "items":{"type":"array","items":{
                "type":"object", "properties":{
                    "id":{"type":["string","number"],"description":"Item name in failures; defaults to its 0-based index."},
                    "steps":{"type":"array","items":steps},
                    "expect":ref_("condition"),
                },
            }},
            "settleMs":range(0,MAX_WAIT_MS,1000),
            "stopOnMismatch":{"type":"boolean","default":false},
        }),
        true,
    );
    schema["required"] = json!(["items"]);
    schema["if"] = key("display");
    schema["then"] = json!({"properties":{"items":{"items":{"properties":{"steps":{"items":{
        "properties":{"background":{"const":false}}
    }}}}}}});
    schema["$defs"] = json!({"target":target,"targetObject":target_object,"point":frame_schema(false),"condition":condition});
    schema
}

fn tool(
    name: &str,
    title: &str,
    description: &str,
    schema: Value,
    read_only: bool,
    destructive: bool,
    idempotent: bool,
) -> Value {
    let annotations = if read_only {
        json!({"readOnlyHint":true,"openWorldHint":true})
    } else {
        json!({"readOnlyHint":false,"destructiveHint":destructive,"idempotentHint":idempotent,"openWorldHint":true})
    };
    json!({"name":name,"title":title,"description":description,"inputSchema":schema,"annotations":annotations})
}

/// The desktop and browser `tools/list` definitions.
pub fn definitions() -> Value {
    let mut find = select_window(
        json!({
            "role": {"type":"string"}, "name":{"type":"string"}, "value":{"type":"string"},
            "limit":range(1,200,20), "at":frame_schema(false), "focused":{"const":true},
        }),
        false,
    );
    let filters = required_any(&["role", "name", "value", "limit"]);
    find["allOf"] = json!([{"oneOf":[
        {"not":required_any(&["at","focused"])},
        {"required":["at"],"not":{"anyOf":[key("focused"),filters]}},
        {"required":["focused"],"not":{"anyOf":[key("at"),filters]}},
    ]}]);
    let mut observe = select_window(
        json!({
            "ref":property("string", "Restrict to this subtree; its root becomes depth 0."),
            "maxDepth": {"type":"integer","minimum":0}, "maxNodes":range(1,5000,800),
            "diff":{"type":"boolean"},"screenshot":{"type":"boolean"},
        }),
        false,
    );
    observe["not"] = json!({"required":["ref","diff"],"properties":{"diff":{"const":true}}});
    let mut inspect = object(json!({"ref":{"type":"string"}}));
    inspect["required"] = json!(["ref"]);
    let mut open = object(json!({
        "app":property("string", "Exact id or native app path, then exact name, then unique substring."),
        "item":property("string", "Absolute path, ~/path, or URL including file://. Relative paths are not accepted."),
        "reveal":property("boolean", "Show the item selected in the file manager instead of opening it (local path, no app override)."),
        "activate": {"type":"boolean","default":false,"description":"Bring it to the front where the platform allows."},
        "waitMs":range(0,10000,3000),
    }));
    open["anyOf"] = json!([key("app"), key("item")]);
    let mut clipboard =
        object(json!({"action":{"enum":["read","write"]},"text":{"type":"string"}}));
    clipboard["required"] = json!(["action"]);
    clipboard["if"] = json!({"properties":{"action":{"const":"write"}}});
    clipboard["then"] = key("text");
    clipboard["else"] = json!({"not":key("text")});

    let mut definitions = vec![
        tool("desktop_info", "Inspect the desktop session", "Check display ids and bounds, the focused window, and what this session allows. Capabilities are true or a reason; lock and secure-input status are included when known.", object(json!({})), true, false, true),
        tool("desktop_windows", "List windows", "Find a window id, or wait for a window to appear. App name/id/process matches case-insensitively (exact before partial); title is a case-insensitive substring. Rows include bounds, focus and minimized state when known.", object(json!({"app":{"type":"string"},"title":{"type":"string"},"waitMs":range(0,10000,0)})), true, false, true),
        tool("desktop_observe", "Observe a window", "Read the accessibility hierarchy when discovering controls. Each line includes role, name, ref, and available value, state and actions. diff reports additions, removals and changes since the last whole-window observation; screenshot adds pixels and their frame id.", observe, true, false, true),
        tool("desktop_find", "Find elements", "Find controls by case-insensitive parts of role, name or value (fields are ANDed), hit-test at a screenshot pixel, or read the focused element. Returns observe-style lines with refs; reports if the walk of up to 5000 nodes was incomplete.", find, true, false, true),
        tool("desktop_inspect", "Inspect an element", "Use a ref from observe or find to read live value, states, actions, screen bounds, extra attributes, parent ref and child count without rereading the tree.", inspect, true, false, true),
        tool("desktop_menu", "List menu commands", "Discover accessible menu-bar paths without opening menus. Omit path for top-level menus; supply it to list up to 150 descendants depth-first. Rows identify enabled, checked and submenu items.", select_window(json!({"path":menu_path()}),false), true, false, true),
        tool("desktop_run", "Run a plan", "Batch actions and checks. Each item's expect is polled for up to settleMs. Prefer accessibility; pointer/key/text input needs background, takeover, or both. Takeover shows a banner and stops on user input or Esc twice. Display plans use takeover and pixel points until a window step selects a window. Returns counts, failed items, named reads, warnings and final target. Never replay uncertain input blindly.", run_schema(), false, true, false),
        tool("desktop_screenshot", "Capture a window or display", "Use pixels when accessibility cannot see the control. Returns PNG and a frame id for coordinate input. Region takes pixels of an earlier frame and captures that area afresh; it has a new id but does not replace the default frame.", select_window(json!({"region":frame_schema(true),"maxWidth":range(1,3840,1280),"maxHeight":range(1,2400,896)}),true), true, false, true),
        tool("desktop_apps", "List installed apps", "Find launchable apps, including those without windows. Query matches a case-insensitive substring; runningOnly restricts the results to apps with running processes.", object(json!({"query":{"type":"string"},"runningOnly":{"type":"boolean"},"limit":{"type":"integer","minimum":1,"default":50}})), true, false, true),
        tool("desktop_open", "Open an app, file or URL", "Launch or reopen an app, open an item with its handler, or reveal a local file. Returns newly opened windows or the handler's existing windows after waitMs. Uses the desktop input lock.", open, false, true, false),
        tool("desktop_clipboard", "Read or write clipboard text", "Use this for the desktop's shared text clipboard, not an accessibility field. read returns text or null. write replaces the previous clipboard contents and uses the desktop input lock.", clipboard, false, true, false),
    ];
    definitions.extend(crate::browser::tools::definitions());
    json!(definitions)
}
