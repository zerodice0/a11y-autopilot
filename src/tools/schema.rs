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
    properties["window"] = property("string", "Window id (wN or pNwM) from desktop_windows.");
    properties["app"] = property("string", "App name, not a window title: selects its only window without listing first. On ambiguity use a returned window id.");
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
        "gesture" => (false, &["steps", "takeover"]),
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
        "key" => (true, &["key", "keys", "holdMs", "background", "takeover"]),
        "type" => (true, &["text", "background", "takeover"]),
        "paste" => (true, &["content", "format", "background", "takeover"]),
        "activate" | "bringHere" => (false, &["takeover"]),
        "menu" => (false, &["path"]),
        "window" => (false, &["title", "titlePattern", "app", "timeoutMs"]),
        "read" => (true, &["as"]),
        "if" => (false, &["when", "then", "else", "timeoutMs"]),
        "repeat" => (false, &["steps", "times", "until", "whilst", "maxTimes"]),
        "forEach" => (false, &["in", "as", "steps"]),
        "set" => (true, &["as", "value", "pattern"]),
        _ => unreachable!("step schema for {op}"),
    };
    let mut allowed = vec!["op", "optional"];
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

fn gesture_steps_schema() -> Value {
    let op = |name: &str, mut props: Value, required: &[&str], rule: Value| {
        props["op"] = json!({"const":name});
        let mut out = object(props);
        let mut fields = vec!["op"];
        fields.extend_from_slice(required);
        out["required"] = json!(fields);
        if !rule.is_null() { out["allOf"] = json!([rule]); }
        out
    };
    let at = ref_("point");
    let target = ref_("target");
    let button = json!({"enum":["left","right","middle"]});
    let by_point = json!({"oneOf":[key("at"), key("target")], "not":required_any(&["dx","dy"])});
    let point = json!({"oneOf":[key("at"), key("target")]});
    json!({"type":"array","maxItems":128,"items":{"oneOf":[
        op("down", json!({"at":at,"target":target,"button":button}), &[], point.clone()),
        op("move", json!({"at":at,"target":target,"dx":{"type":"number"},"dy":{"type":"number"},"durationMs":range(0,MAX_WAIT_MS,0)}), &[],
           json!({"oneOf":[by_point,{"required":["dx","dy"],"not":required_any(&["at","target"])}]})),
        op("keyDown", json!({"key":property("string", "One key or modifier (e.g. space, shift, ctrl).")}), &["key"], Value::Null),
        op("keyUp", json!({"key":{"type":"string"}}), &["key"], Value::Null),
        op("buttonDown",json!({"button":button}), &["button"], Value::Null),
        op("buttonUp",json!({"button":button}), &["button"], Value::Null),
        op("scroll",json!({"at":at,"target":target,"dx":{"type":"number"},"dy":{"type":"number"},"pages":property("number","Vertical pages, using the target height.")}), &[],
           json!({"allOf":[point,{"oneOf":[{"required":["pages"],"not":required_any(&["dx","dy"])},{"not":key("pages"),"allOf":[required_any(&["dx","dy"])]}]}]})),
        op("wait",json!({"ms":{"type":"integer","minimum":0,"maximum":MAX_WAIT_MS}}), &["ms"], Value::Null),
        op("screenshot",json!({"as":property("string","Optional name for the returned image frame.")}), &[], Value::Null),
        op("up",json!({}), &[], Value::Null)
    ]}})
}

fn gesture_schema() -> Value {
    // Like desktop_run's gesture step, this tool validates the sequence in
    // parse_gesture_steps. Keep the nested operation schemas in desktop_run.
    let steps = json!({
        "type":"array", "maxItems":128, "items":{"type":"object"},
        "description":"Gesture ops: down(at|target,button?), move(at|target|dx+dy,durationMs?), keyDown/keyUp(key), buttonDown/buttonUp(button), scroll(at|target,dx/dy|pages), wait(ms), screenshot(as?), up. Buttons: left, right, middle.",
    });
    let mut start = select_window(json!({
        "action":{"const":"start"},
        "steps":steps,
        "screenshot":{"type":"boolean"},
        "idleMs":range(1,60000,10000),
        "takeover":{"const":true},
        "showCursor":property("boolean","Show the visual cursor while the gesture moves and holds buttons."),
    }), false);
    start["required"] = json!(["action"]);
    let needs_steps = json!({"anyOf":[
        {"required":["steps"],"properties":{"steps":{"minItems":1}}},
        {"required":["screenshot"],"properties":{"screenshot":{"const":true}}}
    ]});
    start["allOf"] = json!([needs_steps]);
    let mut advance = object(json!({"action":{"const":"advance"},
        "gesture":{"type":"string"}, "steps":steps, "screenshot":{"type":"boolean"}}));
    advance["required"] = json!(["action","gesture"]);
    advance["allOf"] = json!([needs_steps]);
    let mut finish = object(json!({"action":{"const":"finish"},"gesture":{"type":"string"}}));
    finish["required"] = json!(["action","gesture"]);
    json!({"type":"object","oneOf":[start,advance,finish]})
}

fn control_schema() -> Value {
    let mut acquire = object(json!({"action":{"const":"acquire"},
        "reason":{"type":"string","minLength":1}, "durationMs":range(1,600000,60000)}));
    acquire["required"] = json!(["action"]);
    let mut status = object(json!({"action":{"enum":["state","release"]}}));
    status["required"] = json!(["action"]);
    json!({"type":"object","oneOf":[acquire,status]})
}

fn gesture_defs() -> Value {
    let mut target_object = object(json!({
        "ref": property("string", "Element ref eN."),
        "role": property("string", "Normalized or native accessibility role."),
        "name": property("string", "Exact accessible name."),
        "contains": property("string", "Case-insensitive name substring."),
        "value": property("string", "Exact element value."),
        "nth": {"type":"integer", "minimum":0, "description":"0-based document-order index; omit to require one match."},
        "var": property("string", "Element bound by forEach."),
    }));
    target_object["oneOf"] = json!([
        key("ref"), required_any(&["role", "name", "contains", "value", "nth"]), key("var")
    ]);
    json!({
        "target": {"anyOf":[{"type":"string", "description":"Element ref eN."}, ref_("targetObject")]},
        "targetObject":target_object, "point":frame_schema(false), "gestureSteps":gesture_steps_schema(),
    })
}

fn run_schema() -> Value {
    let mut defs = gesture_defs();
    let mut target_properties = defs["targetObject"]["properties"].as_object().unwrap().clone();
    target_properties.remove("value");
    target_properties.remove("var");
    let flat = required_any(&FLAT_TARGET[1..]);
    let selector = json!({"oneOf":[key("target"), key("ref"), flat]});
    let any_target = required_any(&["target", "ref", "role", "name", "contains", "nth"]);
    let point_or_target = json!({"oneOf":[{"required":["at"],"not":any_target}, {"allOf":[ref_("selector"),{"not":key("at")}]}]});
    let optional_target = json!({"anyOf":[ref_("selector"), {"not":any_target}]});
    let activate = json!({"required":["takeover"], "properties":{"takeover":{"const":true}}});
    let automatic = crate::policy::Policy::server().takeover != crate::policy::Takeover::Explicit;
    let pointer_or_keyboard = if automatic {
        json!({})
    } else {
        json!({"anyOf":[
            {"required":["background"], "properties":{"background":{"const":true}}},
            ref_("takeover"),
        ]})
    };
    let takeover = [ref_("takeover")];
    let activation = if automatic { &[][..] } else { &takeover };
    let path = menu_path();
    let scalar = json!({"type":["string","number","boolean"]});
    let literal = json!({"type":["string","number","boolean","null"]});
    let entry = json!({"anyOf":[literal, {"type":"object","additionalProperties":literal}]});
    let find = object(json!({
        "role":{"type":"string"},"name":{"type":"string"},
        "contains":{"type":"string"},"value":{"type":"string"},
    }));
    let loop_count = json!({"type":"integer","minimum":1,"maximum":1000});
    let binding = json!({"properties":{"as":{"pattern":"^[A-Za-z_][A-Za-z0-9_]*$"}}});
    let ms = json!({"type":"integer","minimum":0,"maximum":MAX_WAIT_MS});
    let window_filter = json!({
        "type":"object", "properties": {
            "app":property("string", "Exact app name, id or process before partial match."),
            "title":property("string", "Case-insensitive part of the window title."),
            "titlePattern":property("string", "Unanchored regular expression matched against the title."),
        },
        "anyOf":[{"required":["app"]},{"required":["title"]},{"required":["titlePattern"]}],
        "not":{"required":["title","titlePattern"]},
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
            {"allOf":[ref_("selector"), {"oneOf":[key("equals"),key("value"),key("pattern"),key("state")]}],"not":key("window")},
            {"required":["window","state"],"properties":{"state":{"enum":["exists","gone"]}},"not":required_any(&["target","ref","role","name","contains","equals","value","pattern","nth"])},
        ],
    });
    // The original plan also accepts selector fields directly on a step or condition.
    condition["properties"].as_object_mut().unwrap().extend(target_properties.clone());

    let modifiers = json!({"type":"array","items":{"type":"string"},"description":"Held modifiers (cmd, ctrl, alt, shift; aliases accepted)."});
    let keys = json!({"type":"array","items":{"type":"string"},"description":"Keys held together. In a pointer step, hold them during the action."});
    let endpoint = json!({"oneOf":[ref_("point"),ref_("targetObject")]});
    let mut props = json!({
        "op":{"type":"string"}, "target":ref_("target"),
        "background":property("boolean", "Deliver only to the window, without moving the user's pointer or deliberately activating the app."),
        "takeover":property("boolean", "Allow real input with a banner. If both delivery flags are true, use takeover only when the background route refused before sending anything."),
        "action":property("string", "Named accessibility action (AX prefix optional), e.g. increment or showmenu."),
        "value":entry,
        "optional":property("boolean", "Continue after ordinary failures and report skipped. Does not suppress security, interruption, or partial input failures."),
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
        "content": {"type":"string", "minLength":1, "maxLength":MAX_TYPE_CHARS},
        "format": {"enum":["text","html","markdown"]},
        "prefix": {"type":"string"}, "suffix": {"type":"string"},
        "start": {"type":"integer", "minimum":0}, "end": {"type":"integer", "minimum":0},
        "all": {"const":true}, "place": {"enum":["select","before","after"], "default":"select"},
        "ms":ms, "until":ref_("condition"),"timeoutMs":ms,
        "app":{"type":"string"}, "title":{"type":"string"}, "titlePattern":{"type":"string"},
    });
    let flow_props = json!({
        "as":property("string", "Variable name. Read also records it in reads; an unnamed read uses the item id or <id>.<step>."),
        "pattern":{"type":"string"},
        "when":ref_("condition"),"then":ref_("steps"),"else":ref_("steps"),
        "steps":{"type":"array","minItems":1},
        "times":loop_count,"maxTimes":range(1,1000,100),"whilst":ref_("condition"),
        "in":{"oneOf":[
            {"type":"array","items":entry},
            {"type":"object","required":["find"],"additionalProperties":false,
                "properties":{"find":find,"limit":range(1,10000,10000)}},
        ]},
    });
    let properties = props.as_object_mut().unwrap();
    properties.extend(target_properties);
    properties.extend(flow_props.as_object().unwrap().clone());
    let menu_delivery = json!({"if":{"anyOf":[
        {"required":["background"],"properties":{"background":{"const":true}}},
        ref_("takeover"),
    ]},"then":key("menu")});
    let select = ref_("selector");
    let pointer = ref_("pointer");
    let delivery = ref_("delivery");
    let optional = ref_("optionalTarget");
    let mut steps = json!({
        "type":"object", "properties":props,
        "oneOf":[
            step("press", "Default accessibility action. With menu, choose a command from the opened menu.", &[], &[select.clone(), ref_("menuDelivery")]),
            step("perform", "Named accessibility action; optionally choose from the opened menu.", &["action"], &[select.clone(), ref_("menuDelivery")]),
            step("setValue", "Set a field, slider or checkbox by accessibility.", &["value"], &[select.clone(), json!({"properties":{"value":scalar}})]),
            step("insertText", "Insert by accessibility at end (default) or replace selection.", &["text"], &[select.clone(), json!({"properties":{"at":{"enum":["end","selection"]}}})]),
            step("selectText", "Select text (prefix/suffix disambiguate), a character range, or all. Use place for a caret.", &[], &[select.clone(), json!({"oneOf":[
                {"required":["text"],"properties":{"text":{"minLength":1}},"not":required_any(&["start","end","all"])},
                {"required":["start","end"],"not":required_any(&["text","prefix","suffix","all"])},
                {"required":["all"],"not":required_any(&["text","prefix","suffix","start","end"])},
            ]})]),
            step("focus", "Focus by accessibility.", &[], std::slice::from_ref(&select)),
            step("wait", "Pause for ms or poll until a condition; timeoutMs defaults to settleMs.", &[], &[required_any(&["ms","until"])]),
            step("click", "Click at a target or pixel. Holding needs count 1; menu selects from the opened menu (2 s).", &[], &[pointer.clone(), json!({"if":{"required":["holdMs"],"properties":{"holdMs":{"minimum":1}}},"then":{"properties":{"count":{"const":1}}}})]),
            step("move", "Hover over a target or pixel.", &[], std::slice::from_ref(&pointer)),
            step("gesture", "Hold input within the steps, releasing at the end. Screenshot steps return images.", &["steps"], &[ref_("takeover"), json!({"properties":{"steps":ref_("gestureSteps")}})]),
            step("drag", "Drag from/to or along a path of pixels or targets.", &[], &[delivery.clone(), json!({"oneOf":[{"required":["from","to"],"not":key("path")},{"required":["path"],"not":required_any(&["from","to"]),"properties":{"path":{"type":"array","minItems":2,"items":endpoint}}}]})]),
            step("scroll", "Scroll at a target or pixel with a nonzero delta.", &[], &[pointer, json!({"anyOf":[{"required":["dx"],"properties":{"dx":{"not":{"const":0}}}},{"required":["dy"],"properties":{"dy":{"not":{"const":0}}}}]})]),
            step("key", "Send a chord or hold keys and release in reverse. Verify focus if targeted.", &[], &[delivery.clone(), optional.clone(), json!({"oneOf":[key("key"),key("keys")],"properties":{"keys":{"minItems":1,"uniqueItems":true}}})]),
            step("type", "Type Unicode, newline or tab. Verify focus if targeted.", &["text"], &[delivery.clone(), optional.clone(), json!({"properties":{"text":{"minLength":1,"maxLength":MAX_TYPE_CHARS}}})]),
            step("paste", "Verify focus, then paste. Do not retry paste_uncertain. Concealed clipboards are refused. Markdown becomes HTML.", &["content","format"], &[delivery, optional]),
            step("activate", "Bring the window to the front and leave it there.", &[], activation),
            step("bringHere", "Move to the current virtual desktop without activating.", &[], &takeover),
            step("menu", "Run a menu-bar command by path without opening the menus.", &["path"], &[json!({"properties":{"path":path}})]),
            step("window", "Wait for one matching window. titlePattern is an unanchored regex, mutually exclusive with title.", &[], &[required_any(&["title","titlePattern","app"]), json!({"not":{"required":["title","titlePattern"]}})]),
            step("read", "Record a value in reads; as also binds a variable. Secure fields are refused.", &[], std::slice::from_ref(&select)),
        ],
    });
    steps["oneOf"].as_array_mut().unwrap().extend([
            step("if", "Choose one branch. Test once unless timeoutMs is set.", &["when","then"], &[]),
            step("repeat", "Run times, until true after a body, or whilst true before it. Exceeding maxTimes fails with repeat_limit.", &["steps"], &[json!({"oneOf":[
                {"required":["times"],"not":required_any(&["maxTimes","until","whilst"])},
                {"required":["until"],"not":required_any(&["times","whilst"])},
                {"required":["whilst"],"not":required_any(&["times","until"])},
            ]}), json!({"properties":{"steps":ref_("steps")}})]),
            step("forEach", "Run over a list or one snapshot of matching elements. Use target: {var: name} for an element.", &["in","as","steps"], &[binding.clone(), json!({"properties":{"steps":ref_("steps")}})]),
            step("set", "Bind a literal or the first regex capture from an element value. Without pattern, bind the entire element value.", &["as"], &[binding, json!({"oneOf":[
                {"required":["value"],"not":required_any(&["target","ref","role","name","contains","nth","pattern"])},
                {"allOf":[select,{"not":key("value")}]},
            ]})]),
    ]);
    let ops = steps["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["properties"]["op"]["const"].clone())
        .collect();
    steps["properties"]["op"]["enum"] = Value::Array(ops);
    let mut schema = select_window(
        json!({
            "items":{"type":"array","description":"Each item can have steps and one expect object, not an array of expectations. Use separate items for multiple checks.","items":{
                "type":"object", "properties":{
                    "id":{"type":["string","number"],"description":"Item name in failures; defaults to its 0-based index."},
                    "steps":ref_("steps"),
                    "expect":ref_("condition"),
                },
            }},
            "settleMs":range(0,MAX_WAIT_MS,1000),
            "waitForIdleMs":{"type":"integer","minimum":0,"maximum":MAX_WAIT_MS,"default":0,"description":"Require this much user keyboard and click inactivity, with no held keys or buttons, before takeover."},
            "idleTimeoutMs":{"type":"integer","minimum":0,"maximum":MAX_WAIT_MS,"default":30000,"description":"Maximum wait for idle input before refusing takeover."},
            "showCursor":{"type":"boolean","default":false,"description":"Show a separate click-through cursor for pointer steps and accessibility presses."},
            "observe":{"enum":[true,"diff"],"description":"Observe the final window after the plan, even when an item fails. Use true for a full tree or \"diff\" for changes since the previous observation."},
            "stopOnMismatch":{"type":"boolean","default":false,"description":"Stop starting items on failure. In unordered plans, items already in flight can finish."},
            "unordered":{"type":"boolean","default":false,"description":"Run independent items concurrently. Requires window/app and only accessibility press or setValue without menus, synthetic input, variables or optional steps."},
        }),
        true,
    );
    schema["properties"]["plan"] = property("string", "Run the saved plan of this name instead of items. Other arguments override the saved ones.");
    schema["properties"]["vars"] = json!({"type":"object","additionalProperties":entry,
        "description":"Values for ${name} in the steps. A saved plan keeps them as defaults."});
    schema["properties"]["saveAs"] = property("string", "Save this plan under a name if every item passes. Put what changes between runs in vars.");
    schema["oneOf"].as_array_mut().unwrap().push(json!({
        "required":["plan"], "not":required_any(&["window","app","display"]),
    }));
    schema["anyOf"] = json!([
        {"required":["items"], "not":key("plan")},
        {"required":["plan"], "not":required_any(&["items","saveAs"])},
    ]);
    schema["description"] = json!("Plan with at most 8 nested bodies and 10,000 executed steps. Use ${name} or ${name.field} in text, value, name, contains, equals, pattern, path, key and title; regex substitutions are literal. Use $${ to escape.");
    schema["allOf"] = json!([
        {"if":key("display"), "then":{"properties":{"items":{"items":{"properties":{"steps":{"items":{
            "properties":{"background":{"const":false}}
        }}}}}}}},
        {"if":{"required":["unordered"],"properties":{"unordered":{"const":true}}},
            "then":{"not":key("display"),"properties":{"items":{"items":{"properties":{"steps":{"items":{
                "properties":{"op":{"enum":["press","setValue"]},"optional":{"const":false},"background":{"const":false},"takeover":{"const":false}},
                "not":key("menu")
            }}}}}}}}
    ]);
    schema["properties"]["display"]["description"] = json!("Display id, active, or all (the virtual desktop).");
    defs.as_object_mut().unwrap().extend([
        ("condition".into(), condition),
        ("steps".into(), json!({"type":"array","items":ref_("step")})),
        ("step".into(), steps),
        ("selector".into(), selector),
        ("optionalTarget".into(), optional_target),
        ("takeover".into(), activate),
        ("delivery".into(), pointer_or_keyboard),
        ("menuDelivery".into(), menu_delivery),
        ("pointer".into(), json!({"allOf":[
            point_or_target, {"properties":{"at":ref_("point")}}, ref_("delivery"),
        ]})),
    ]);
    schema["$defs"] = defs;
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
    let mut find = object(json!({
        "window":{"type":"string"},"app":{"type":"string"},
        "display":property("string", "Display id, active, or all; at uses native desktop coordinates unless frame is given."),
        "role":{"type":"string"}, "name":{"type":"string"}, "value":{"type":"string"},
        "limit":range(1,200,20), "at":frame_schema(false), "focused":{"const":true},
    }));
    find["properties"]["at"]["properties"]["frame"]["description"] =
        json!("Screenshot frame id (fN). Omit for desktop coordinates with display or the latest screenshot with window/app.");
    let window = json!({"oneOf":[key("window"),key("app")],"not":key("display")});
    find["oneOf"] = json!([
        {"allOf":[window,{"not":required_any(&["at","focused"])}]},
        {"required":["at"],"anyOf":[window,key("display")],
            "not":required_any(&["focused","role","name","value","limit"]),
            "if":key("display"),"then":{"not":required_any(&["window","app"])}},
        {"required":["focused"],"not":required_any(&["display","at","role","name","value","limit"]),
            "if":required_any(&["window","app"]),"then":window},
    ]);
    let mut observe = select_window(
        json!({
            "ref":property("string", "Restrict to this subtree; its root becomes depth 0."),
            "maxDepth": {"type":"integer","minimum":0}, "maxNodes":range(1,5000,800),
            "diff":{"type":"boolean"},"screenshot":{"type":"boolean"},
        }),
        false,
    );
    observe["not"] = json!({"required":["ref","diff"],"properties":{"diff":{"const":true}}});
    let mut inspect = object(
        json!({"ref":{"type":"string"},"fullText":property("boolean", "Read the whole accessible text instead of its value preview.")}),
    );
    inspect["required"] = json!(["ref"]);
    let mut open = object(json!({
        "app":property("string", "Exact id or native app path, then exact name, then unique substring."),
        "item":property("string", "Absolute path, ~/path, or URL including file://. Relative paths are not accepted."),
        "reveal":property("boolean", "Show the item selected in the file manager instead of opening it (local path, no app override)."),
        "activate": {"type":"boolean","default":false,"description":"Bring it to the front where the platform allows."},
        "private": {"type":"boolean","default":false,"description":"Linux: open the named app on a virtual desktop isolated from the user's screen and input."},
        "waitMs":range(0,10000,3000),
    }));
    open["anyOf"] = json!([key("app"), key("item")]);
    open["if"] = json!({"required":["private"],"properties":{"private":{"const":true}}});
    open["then"] = json!({"required":["app"],"not":{"required":["reveal"],"properties":{"reveal":{"const":true}}}});
    let mut clipboard = object(json!({
        "action":{"enum":["read","write"]},
        "format":{"enum":["text","html"]},
        "text":{"type":"string"},
        "html":{"type":"string"},
        "window":property("string", "Select the desktop of this window."),
        "private":property("boolean", "Select the active Linux private desktop, without a window id."),
    }));
    clipboard["not"] =
        json!({"required":["window","private"],"properties":{"private":{"const":true}}});
    clipboard["required"] = json!(["action"]);
    clipboard["if"] = json!({"properties":{"action":{"const":"write"}}});
    clipboard["then"] = json!({"required":["text"], "not":key("format")});
    clipboard["else"] = json!({"not":{"anyOf":[key("text"),key("html")]}});

    let mut frames = select_window(
        json!({
            "kind":{"const":"frames"},
            "count":{"type":"integer","minimum":1,"maximum":120},
            "fps":range(1,15,5),
            "maxWidth":range(1,3840,1280), "maxHeight":range(1,2400,896),
            "durationMs":{"type":"integer","minimum":1,"maximum":120000},
            "saveTo":property("string", "Absolute output directory for individual PNGs; omit for one contact sheet."),
        }),
        true,
    );
    frames["required"] = json!(["kind", "count"]);
    let mut audio = object(json!({
        "kind":{"const":"audio"},
        "durationMs":{"type":"integer","minimum":1,"maximum":300000},
        "saveTo":property("string", "Absolute path to a new .wav file."),
    }));
    audio["required"] = json!(["kind", "durationMs", "saveTo"]);
    let record = json!({"type":"object", "oneOf":[frames,audio]});

    let mut windows = object(json!({
        "app":{"type":"string"},"title":{"type":"string"},
        "titlePattern":property("string", "Unanchored regular expression matched against the title."),
        "waitMs":range(0,10000,0),
    }));
    windows["not"] = json!({"required":["title","titlePattern"]});
    let mut definitions = vec![
        tool("desktop_info", "Inspect the desktop session", "Check display ids and bounds, the focused window, and what this session allows. Capabilities are true or a reason; lock and secure-input status are included when known.", object(json!({})), true, false, true),
        tool("desktop_windows", "List windows", "Find a window id or wait for a window. App matches exact before partial; title matches a case-insensitive substring, or use titlePattern for regex. Rows include bounds, focus and minimized state when known.", windows, true, false, true),
        tool("desktop_observe", "Observe a window", "Read the accessibility hierarchy when discovering controls. Each line includes role, name, ref, and available value, state and actions. diff reports additions, removals and changes since the last whole-window observation; screenshot adds pixels and their frame id.", observe, true, false, true),
        tool("desktop_find", "Find elements", "Find controls within a window or app. Use focused: true without a window for system focus, or display with at for hit testing; both return the associated window and element.", find, true, false, true),
        tool("desktop_inspect", "Inspect an element", "Use a ref from observe or find to read live value, states, actions, screen bounds, extra attributes, parent ref and child count without rereading the tree.", inspect, true, false, true),
        tool("desktop_menu", "List menu commands", "Discover accessible menu-bar paths without opening menus. Omit path for top-level menus; supply it to list up to 150 descendants depth-first. Rows identify enabled, checked and submenu items and available shortcuts. On macOS the target becomes key within its own app while reading, without deliberate foreground activation.", select_window(json!({"path":menu_path()}),false), !cfg!(target_os = "macos"), false, true),
        tool("desktop_run", "Run a plan", "Batch actions in items[].steps and verify items[].expect within settleMs. Prefer accessibility. Pointer and keyboard input needs background, takeover, both, or a server delivery policy. Takeover shows a banner and stops on user input or Esc twice. Display plans use takeover and pixels until a window step picks a window. Never replay uncertain input. saveAs saves a passing plan; replay with plan and vars.", run_schema(), false, true, false),
        tool("desktop_gesture", "Hold input across calls", "Start takeover on one window, advance it, or finish it. screenshot:true captures while input is held. Idle, 120 s total, or intervention releases input. Always finish in cleanup. See desktop_run's gesture operation for step arguments.", gesture_schema(), false, true, false),
        tool("desktop_control", "Reserve desktop input", "Acquire, release or inspect the input lock. Desktop runs on this connection reuse it. The visible banner and lock expire automatically. Double Escape cancels control on macOS and X11; any user input cancels it on Wayland.", control_schema(), false, true, false),
        tool("desktop_screenshot", "Capture a window or display", "Returns a PNG and a frame id for coordinate input. Use display: all for the virtual desktop. Region takes pixels of an earlier frame without replacing the default frame. saveTo writes a new PNG; image: false returns metadata only.", select_window(json!({"region":frame_schema(true),"maxWidth":range(1,3840,1280),"maxHeight":range(1,2400,896),"saveTo":property("string","Absolute path to a new .png file."),"image":{"type":"boolean","default":true}}),true), false, false, false),
        tool("desktop_record", "Record frames or system audio", "Sample a window or display on an interval. Returns frame ids and either a contact sheet of changed frames or individual saved PNGs. Audio records system playback only to a new WAV and requires operator opt-in.", record, false, false, false),
        tool("desktop_annotate", "Annotate a window or display", "Present or edit click-through marks, inspect their IDs, or render only the transparent PNG.", super::annotate::schema(), false, false, false),
        tool("desktop_apps", "List installed apps", "Find launchable apps, including those without windows. Query matches a case-insensitive substring; runningOnly restricts the results to apps with running processes.", object(json!({"query":{"type":"string"},"runningOnly":{"type":"boolean"},"limit":{"type":"integer","minimum":1,"default":50}})), true, false, true),
        tool("desktop_open", "Open an app, file or URL", "Launch or reopen an app, open an item with its handler, or reveal a local file. Returns newly opened windows or the handler's existing windows after waitMs. Uses the desktop input lock.", open, false, true, false),
        tool("desktop_clipboard", "Read or write clipboard text or HTML", "Read returns the requested text or HTML format, or null when absent. Write replaces the clipboard with plain text and optional HTML, under the desktop input lock.", clipboard, false, true, false),
    ];
    definitions.extend(crate::browser::tools::definitions());
    json!(definitions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{engine::plan::parse_run_args_for, policy::Takeover};
    use std::collections::BTreeSet;

    fn check_fields(properties: &Value, fields: impl IntoIterator<Item = impl AsRef<str>>) {
        for field in fields {
            let field = field.as_ref();
            assert!(properties.get(field).is_some(), "missing property {field:?}");
        }
    }

    #[test]
    fn desktop_run_schema_names_parser_operations_and_fields() {
        let schema = run_schema();
        let defs = &schema["$defs"];
        let props = &defs["step"]["properties"];
        let condition = json!({"target":{"role":"checkbox","name":"Box","contains":"ox","value":"0","nth":0},"state":"checked"});
        let point = json!({"x":1,"y":2,"frame":"f1"});
        let gesture = json!([
            {"op":"down","at":point,"button":"left"},
            {"op":"move","dx":10,"dy":2,"durationMs":5},
            {"op":"scroll","target":"e1","dx":1,"dy":2},
            {"op":"scroll","at":point,"pages":1},
            {"op":"keyDown","key":"shift"}, {"op":"keyUp","key":"shift"},
            {"op":"buttonDown","button":"middle"}, {"op":"buttonUp","button":"middle"},
            {"op":"wait","ms":1}, {"op":"screenshot","as":"frame"}, {"op":"up"}
        ]);
        let steps = json!([
            {"op":"press","name":"Box","role":"checkbox","contains":"ox","nth":0,"menu":["One"],"background":true,"optional":true},
            {"op":"perform","ref":"e1","action":"increment","menu":["One"],"takeover":true},
            {"op":"focus","target":{"ref":"e1"}},
            {"op":"setValue","target":"e1","value":"note"},
            {"op":"insertText","target":"e1","text":"note","at":"selection"},
            {"op":"selectText","target":"e1","text":"note","prefix":"a","suffix":"b","place":"after"},
            {"op":"selectText","target":"e1","start":0,"end":1},
            {"op":"selectText","target":"e1","all":true},
            {"op":"wait","ms":1,"until":condition,"timeoutMs":2},
            {"op":"click","at":point,"button":"right","count":1,"modifiers":["ctrl"],"keys":["a"],"holdMs":10,"menu":["One"],"background":true},
            {"op":"move","target":"e1","takeover":true},
            {"op":"gesture","takeover":true,"steps":gesture},
            {"op":"drag","from":point,"to":{"ref":"e1"},"button":"middle","modifiers":["shift"],"keys":["a"],"durationMs":10,"takeover":true},
            {"op":"drag","path":[point,{"ref":"e1"}],"background":true},
            {"op":"scroll","at":point,"dx":1,"dy":2,"modifiers":["ctrl"],"takeover":true},
            {"op":"key","target":"e1","key":"return","holdMs":5,"takeover":true},
            {"op":"key","keys":["a","b"],"background":true},
            {"op":"type","target":"e1","text":"note","takeover":true},
            {"op":"paste","target":"e1","content":"note","format":"text","takeover":true},
            {"op":"activate","takeover":true}, {"op":"bringHere","takeover":true},
            {"op":"menu","path":["One","Two"]},
            {"op":"window","app":"Editor","titlePattern":"Document","timeoutMs":1},
            {"op":"window","title":"Document"},
            {"op":"read","target":"e1","as":"before"},
            {"op":"if","when":{"ref":"e1","equals":"on"},"then":[{"op":"wait","ms":1}],"else":[],"timeoutMs":3},
            {"op":"repeat","times":2,"steps":[{"op":"wait","ms":1}]},
            {"op":"repeat","until":{"ref":"e1","value":true},"maxTimes":3,"steps":[{"op":"wait","ms":1}]},
            {"op":"repeat","whilst":{"ref":"e1","pattern":"on"},"steps":[{"op":"wait","ms":1}]},
            {"op":"forEach","in":{"find":{"role":"checkbox","name":"Box","contains":"ox","value":"0"},"limit":2},"as":"box","steps":[{"op":"press","target":{"var":"box"}}]},
            {"op":"set","as":"part","target":"e1","pattern":"(a)"}
        ]);
        let item = json!({
            "id":"document","steps":steps, "expect":{"window":{"app":"Editor","title":"Document"},"state":"exists"}
        });
        let args = json!({
            "window":"w1","items":[item],"vars":{"note":"text"},"settleMs":2,"showCursor":true,
            "waitForIdleMs":1,"idleTimeoutMs":10,"observe":"diff","stopOnMismatch":true,"unordered":false
        });
        parse_run_args_for(&args, Takeover::Explicit).unwrap();

        // Compare to the parser's own exhaustive operation list, not just to
        // the operations present in the examples.
        let error = parse_run_args_for(
            &json!({"app":"Editor","items":[{"steps":[{"op":"missing"}]}]}),
            Takeover::Explicit,
        ).expect_err("unknown operation must be rejected");
        let accepted: BTreeSet<_> = error.rsplit_once("(expected ").unwrap().1
            .trim_end_matches(')').split(", ").collect();
        let advertised: BTreeSet<_> = props["op"]["enum"].as_array().unwrap().iter()
            .map(|op| op.as_str().unwrap()).collect();
        assert_eq!(advertised, accepted);
        assert_eq!(steps.as_array().unwrap().iter().map(|step| step["op"].as_str().unwrap()).collect::<BTreeSet<_>>(), accepted);
        for step in steps.as_array().unwrap() {
            let op = &step["op"];
            let branch = defs["step"]["oneOf"].as_array().unwrap().iter()
                .find(|branch| branch["properties"]["op"]["const"] == *op).unwrap();
            for field in step.as_object().unwrap().keys() {
                check_fields(props, [field]);
                assert!(branch["propertyNames"]["enum"].as_array().unwrap().contains(&json!(field)), "{op} omits {field}");
            }
        }
        for step in gesture.as_array().unwrap() {
            let branch = defs["gestureSteps"]["items"]["oneOf"].as_array().unwrap().iter()
                .find(|branch| branch["properties"]["op"]["const"] == step["op"]).unwrap();
            check_fields(&branch["properties"], step.as_object().unwrap().keys());
        }
        check_fields(&schema["properties"], args.as_object().unwrap().keys());
        check_fields(&schema["properties"], ["app", "display", "plan", "saveAs"]);
        check_fields(&schema["properties"]["items"]["items"]["properties"], item.as_object().unwrap().keys());
        check_fields(&defs["condition"]["properties"], ["target", "ref", "role", "name", "contains", "nth", "state", "window", "equals", "value", "pattern"]);
        check_fields(&defs["condition"]["properties"]["window"]["properties"], ["app", "title", "titlePattern"]);
        check_fields(&defs["targetObject"]["properties"], ["ref", "var", "role", "name", "contains", "value", "nth"]);
        check_fields(&defs["point"]["properties"], point.as_object().unwrap().keys());
        check_fields(&props["in"]["oneOf"][1]["properties"]["find"]["properties"], ["role", "name", "contains", "value"]);
    }
}
