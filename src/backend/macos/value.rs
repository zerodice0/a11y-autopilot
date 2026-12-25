//! Semantic value writes, checked against the value the app actually exposes.

use std::time::{Duration, Instant};

use core_foundation::base::{CFType, TCFType};
use core_foundation::date::CFDate;
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;
use core_foundation_sys::number::CFNumberIsFloatType;

use super::ax::{self, backend_error, scalar, text, AxElement, Scalar};
use crate::backend::{BackendError, BackendResult, ErrorKind, InsertAt, SecureWrite, ValueArg};

const READBACK: Duration = Duration::from_millis(500);

pub(super) fn is_secure(el: &AxElement) -> BackendResult<bool> {
    let attrs = el.attributes(&["AXRole", "AXSubrole"])
        .map_err(|code| backend_error(code, "identifying the password field"))?;
    Ok(text(&attrs[0]).as_deref() == Some("AXSecureTextField")
        || text(&attrs[1]).as_deref() == Some("AXSecureTextField"))
}

pub(super) fn secure_length(el: &AxElement) -> Option<usize> {
    if !is_secure(el).ok()? {
        return None;
    }
    match scalar(el.attribute("AXNumberOfCharacters").ok().flatten().as_ref()?)? {
        Scalar::Number(n) if n >= 0.0 && n.fract() == 0.0 => Some(n as usize),
        _ => None,
    }
}

pub(super) fn write_secure(el: &AxElement, write: SecureWrite<'_>) -> BackendResult<Option<usize>> {
    if !is_secure(el)? {
        return Err(BackendError::new(ErrorKind::Stale, "the element is not a password field"));
    }
    secure_edit(
        || {
            let pid = el.pid().ok_or_else(|| BackendError::stale("the text field has no owner"))?;
            refuse_web_text(el, pid)
        },
        || write_secure_native(el, write),
    )
}

fn secure_edit<T>(
    check_owner: impl FnOnce() -> BackendResult<()>,
    write: impl FnOnce() -> BackendResult<T>,
) -> BackendResult<T> {
    check_owner().map_err(|_| BackendError::unsupported_preflight(
        "AX password writes require a native field; use type with this password field as the explicit target",
    ))?;
    write()
}

fn write_secure_native(el: &AxElement, write: SecureWrite<'_>) -> BackendResult<Option<usize>> {
    let set = |attribute, value: &CFType| {
        el.set_attribute(attribute, value)
            .map_err(|code| backend_error(code, "editing a password field"))
    };
    match write {
        SecureWrite::Replace(text) => {
            set("AXValue", &CFString::new(text).as_CFType())?;
            Ok(Some(text.encode_utf16().count()))
        }
        SecureWrite::Insert(text, at) => {
            let length = secure_length(el);
            let removed = match at {
                InsertAt::End => {
                    let range = length.and_then(|n| isize::try_from(n).ok()).and_then(|n| ax::range_value(n, 0))
                        .ok_or_else(|| BackendError::unsupported("the password field does not expose its end position"))?;
                    set("AXSelectedTextRange", &range)?;
                    Some(0)
                }
                InsertAt::Selection => el
                    .attribute("AXSelectedTextRange").ok().flatten()
                    .and_then(|v| ax::value_range(&v))
                    .and_then(|(_, count)| usize::try_from(count).ok()),
            };
            set("AXSelectedText", &CFString::new(text).as_CFType())?;
            Ok(length.zip(removed).and_then(|(length, removed)| {
                length.checked_sub(removed)?.checked_add(text.encode_utf16().count())
            }))
        }
    }
}

pub(super) fn display(value: &CFType) -> Option<String> {
    if let Some(date) = value.downcast::<CFDate>() {
        return date_string(&date);
    }
    if let Some(number) = value.downcast::<CFNumber>() {
        if is_integer(&number) {
            return number.to_i64().map(|n| n.to_string());
        }
    }
    match scalar(value)? {
        Scalar::Text(s) => Some(s),
        Scalar::Number(n) => Some(n.to_string()),
        Scalar::Bool(b) => Some(b.to_string()),
    }
}

fn is_integer(number: &CFNumber) -> bool {
    // SAFETY: this is a live CFNumber obtained by type-checked downcasting.
    unsafe { CFNumberIsFloatType(number.as_concrete_TypeRef()) == 0 }
}

fn read(el: &AxElement) -> BackendResult<Option<CFType>> {
    el.attribute("AXValue")
        .map_err(|e| backend_error(e, "reading AXValue"))
}

fn editable(role: &str) -> bool {
    matches!(
        role,
        "AXTextField" | "AXTextArea" | "AXComboBox" | "AXSearchField"
    )
}

fn refuse_web_text(el: &AxElement, pid: u32) -> BackendResult<()> {
    if super::background::is_chromium(pid) {
        return Err(BackendError::unsupported(
            "Chromium and Electron text writes can appear in AX without editing the app; use key/type and verify the result",
        ));
    }
    let mut parent = el.clone();
    for _ in 0..64 {
        let role = parent
            .attribute("AXRole")
            .map_err(|e| backend_error(e, "checking the text field's owner"))?;
        match text(&role).as_deref() {
            Some("AXWebArea") => return Err(BackendError::unsupported(
                "web text requires key/type input and readback; AX writes can be ignored by the page",
            )),
            Some("AXWindow" | "AXApplication") => return Ok(()),
            _ => {}
        }
        let Some(next) = parent
            .element_attribute("AXParent")
            .map_err(|e| backend_error(e, "checking the text field's owner"))?
        else {
            break;
        };
        if next.pid() != Some(pid) || next == parent {
            break;
        }
        parent = next;
    }
    Err(BackendError::unsupported(
        "cannot establish that the field is native editable text",
    ))
}

pub(super) fn native_text_target(el: &AxElement, pid: u32) -> bool {
    super::require_nonsecure(el).is_ok() && refuse_web_text(el, pid).is_ok()
}

pub(super) fn set(el: &AxElement, arg: &ValueArg) -> BackendResult<()> {
    super::require_nonsecure(el)?;
    let pid = el
        .pid()
        .ok_or_else(|| BackendError::new(ErrorKind::Stale, "the element has no owning process"))?;
    let role = el
        .attribute("AXRole")
        .map_err(|e| backend_error(e, "reading the control's role"))?;
    let role =
        text(&role).ok_or_else(|| BackendError::unsupported("the control's role is unknown"))?;
    let front = super::background::native_front_pid();
    if role == "AXPopUpButton" {
        let ValueArg::Text(wanted) = arg else {
            return Err(BackendError::failed(
                "a popup takes the exact option title as text",
            ));
        };
        return set_popup(el, wanted, pid);
    }
    if editable(&role) {
        refuse_web_text(el, pid)?;
    }
    let current = read(el)?;
    if let Some(date) = current.as_ref().and_then(|v| v.downcast::<CFDate>()) {
        let ValueArg::Text(wanted) = arg else {
            return Err(date_error(&date));
        };
        let seconds = parse_date(wanted, &date).ok_or_else(|| date_error(&date))?;
        let value = CFDate::new(seconds);
        check_front(front, pid)?;
        return verify_write(
            el,
            "AXValue",
            &value.as_CFType(),
            |v| {
                v.and_then(|v| v.downcast::<CFDate>())
                    .is_some_and(|d| d.abs_time() == seconds)
            },
            |v| format!("date or time was not applied; AX reads {}", describe(v)),
        );
    }
    if let Some(number) = current.as_ref().and_then(|v| v.downcast::<CFNumber>()) {
        return set_number(el, arg, &number, front, pid);
    }
    let (value, wanted_text) = match arg {
        ValueArg::Text(s) => (CFString::new(s).as_CFType(), Some(s.as_str())),
        ValueArg::Bool(b) => (
            core_foundation::boolean::CFBoolean::from(*b).as_CFType(),
            None,
        ),
        ValueArg::Number(_) => {
            return Err(BackendError::unsupported(
                "this control does not expose a numeric value",
            ))
        }
    };
    let mut attr = "AXValue";
    if let Some(wanted) = wanted_text.filter(|_| editable(&role)) {
        if current.as_ref().and_then(display).as_deref() == Some(wanted) {
            return Ok(());
        }
        if el
            .settable("AXSelectedTextRange")
            .map_err(|e| backend_error(e, "checking selection"))?
            && el
                .settable("AXSelectedText")
                .map_err(|e| backend_error(e, "checking editable selection"))?
        {
            let app = AxElement::application(pid);
            if front != Some(pid)
                && app
                    .element_attribute("AXFocusedUIElement")
                    .ok()
                    .flatten()
                    .as_ref()
                    != Some(el)
            {
                check_front(front, pid)?;
                let yes = core_foundation::boolean::CFBoolean::true_value().as_CFType();
                el.set_attribute("AXFocused", &yes)
                    .map_err(|e| backend_error(e, "focusing the field before editing"))?;
            }
            if front != Some(pid)
                || app
                    .element_attribute("AXFocusedUIElement")
                    .ok()
                    .flatten()
                    .as_ref()
                    == Some(el)
            {
                let count = current
                    .as_ref()
                    .and_then(|v| v.downcast::<CFString>())
                    .ok_or_else(|| {
                        BackendError::unsupported("the field does not expose the text to replace")
                    })?
                    .char_len();
                check_front(front, pid)?;
                super::set_range(el, 0, count)?;
                attr = "AXSelectedText";
            }
        }
    }
    check_front(front, pid)?;
    verify_write(
        el,
        attr,
        &value,
        |actual| match (arg, actual.and_then(scalar)) {
            (ValueArg::Text(wanted), Some(Scalar::Text(actual))) => *wanted == actual,
            (ValueArg::Bool(wanted), Some(Scalar::Bool(actual))) => *wanted == actual,
            (ValueArg::Bool(wanted), Some(Scalar::Number(actual))) => {
                actual == f64::from(u8::from(*wanted))
            }
            _ => false,
        },
        |actual| {
            if let Some(wanted) = wanted_text {
                // Do not publish the requested text or a provider's echo on failure.
                let actual = actual.and_then(display).map(|s| s.chars().count());
                format!("text replacement of {} characters was not confirmed; read-back character count: {actual:?}", wanted.chars().count())
            } else {
                format!(
                    "the control did not accept the value; AX reads {}",
                    describe(actual)
                )
            }
        },
    )
}

fn check_front(front: Option<u32>, pid: u32) -> BackendResult<()> {
    if front != Some(pid) && super::background::native_front_pid() == Some(pid) {
        Err(BackendError::failed(
            "the target came to the front before the AX write; observe it again",
        ))
    } else {
        Ok(())
    }
}

fn verify_write(
    el: &AxElement,
    attribute: &str,
    value: &CFType,
    expected: impl Fn(Option<&CFType>) -> bool,
    mismatch: impl Fn(Option<&CFType>) -> String,
) -> BackendResult<()> {
    let write = el.set_attribute(attribute, value);
    if let Err(e) = write {
        if e != ax::AX_ERROR_CANNOT_COMPLETE {
            return Err(backend_error(e, "setting the value"));
        }
    }
    let deadline = Instant::now() + READBACK;
    loop {
        super::require_nonsecure(el)?;
        let actual = match read(el) {
            Err(e) if e.kind == ErrorKind::Stale => {
                return Err(BackendError::new(ErrorKind::Stale, "the value was sent, but the element was rebuilt; observe and read the new reference before retrying"));
            }
            other => other,
        };
        if actual.as_ref().is_ok_and(|v| expected(v.as_ref())) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return match actual {
                Ok(Some(actual)) if write.is_ok() => Err(BackendError::failed(mismatch(Some(&actual)))),
                _ => Err(BackendError::new(ErrorKind::Busy, format!("the value may have been sent, but readback could not confirm it; observe before retrying ({})", mismatch(actual.ok().flatten().as_ref())))),
            };
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn describe(value: Option<&CFType>) -> String {
    value.and_then(display).unwrap_or_else(|| "no value".into())
}

fn plain_decimal(s: &str) -> Option<(f64, String)> {
    let digits = s.strip_prefix(['-', '+']).unwrap_or(s);
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    if s.len() > 32
        || whole.is_empty()
        || (digits.contains('.') && fraction.is_empty())
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some((s.parse().ok()?, canonical(s)))
}

fn canonical(s: &str) -> String {
    let digits = s.strip_prefix(['-', '+']).unwrap_or(s);
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    let whole = whole.trim_start_matches('0');
    let fraction = fraction.trim_end_matches('0');
    if whole.is_empty() && fraction.is_empty() {
        return "0".into();
    }
    let sign = if s.starts_with('-') { "-" } else { "" };
    let whole = if whole.is_empty() { "0" } else { whole };
    if fraction.is_empty() {
        format!("{sign}{whole}")
    } else {
        format!("{sign}{whole}.{fraction}")
    }
}

fn set_number(
    el: &AxElement,
    arg: &ValueArg,
    current: &CFNumber,
    front: Option<u32>,
    pid: u32,
) -> BackendResult<()> {
    let invalid = || {
        BackendError::failed(format!("use a plain decimal of at most 32 characters without lost digits; the control currently reads {}", describe(Some(&current.as_CFType()))))
    };
    let owned;
    let raw = match arg {
        ValueArg::Number(n)
            if n.is_finite() && !(n.fract() == 0.0 && n.abs() > 9_007_199_254_740_991.0) =>
        {
            owned = n.to_string();
            owned.as_str()
        }
        ValueArg::Text(s) => s.as_str(),
        ValueArg::Bool(b) => {
            if *b {
                "1"
            } else {
                "0"
            }
        }
        _ => return Err(invalid()),
    };
    let (n, digits) = plain_decimal(raw).ok_or_else(invalid)?;
    let exact = if is_integer(current) && !digits.contains('.') {
        Some(digits.parse::<i64>().map_err(|_| invalid())?)
    } else {
        if n.to_string() != digits && !(n == 0.0 && digits == "0") {
            return Err(invalid());
        }
        None
    };
    if !el
        .settable("AXValue")
        .map_err(|e| backend_error(e, "checking whether the number is writable"))?
    {
        let actions = el
            .action_names()
            .map_err(|e| backend_error(e, "reading the numeric control's actions"))?;
        let alternative: Vec<_> = actions
            .iter()
            .filter(|a| matches!(a.as_str(), "AXIncrement" | "AXDecrement"))
            .map(String::as_str)
            .collect();
        return Err(BackendError::unsupported(if alternative.is_empty() {
            "AXValue is not writable on this numeric control".into()
        } else {
            format!(
                "AXValue is not writable; use perform with {}",
                alternative.join(" or ")
            )
        }));
    }
    let attrs = el
        .attributes(&["AXMinValue", "AXMaxValue"])
        .unwrap_or_default();
    let bound = attrs
        .first()
        .and_then(Option::as_ref)
        .filter(|v| matches!(scalar(v), Some(Scalar::Number(x)) if n < x))
        .or_else(|| {
            attrs
                .get(1)
                .and_then(Option::as_ref)
                .filter(|v| matches!(scalar(v), Some(Scalar::Number(x)) if n > x))
        });
    let cf = exact
        .map_or_else(|| CFNumber::from(n), CFNumber::from)
        .as_CFType();
    check_front(front, pid)?;
    verify_write(
        el,
        "AXValue",
        &cf,
        |actual| {
            actual
                .and_then(|v| v.downcast::<CFNumber>())
                .is_some_and(|read| {
                    if let Some(exact) = exact {
                        return if is_integer(&read) {
                            read.to_i64() == Some(exact)
                        } else {
                            read.to_f64().is_some_and(|v| v.to_string() == digits)
                        };
                    }
                    read.to_f64().is_some_and(|v| {
                        v == n || (v == f64::from(n as f32) && (n as f32).to_string() == digits)
                    })
                })
        },
        |actual| {
            let bound = bound
                .map(|v| {
                    format!(
                        "; requested value exceeds the range bound {}",
                        describe(Some(v))
                    )
                })
                .unwrap_or_default();
            format!(
                "numeric value was clamped, rounded, or not applied: AX reads {}{bound}",
                describe(actual)
            )
        },
    )
}

fn set_popup(el: &AxElement, wanted: &str, pid: u32) -> BackendResult<()> {
    let window = el
        .element_attribute("AXWindow")
        .map_err(|e| backend_error(e, "finding the popup window"))?
        .ok_or_else(|| BackendError::unsupported("the popup has no accessible window"))?;
    let app = super::apps::app_info(pid, String::new()).ok_or_else(|| {
        BackendError::new(
            ErrorKind::Stale,
            "the popup's application is no longer running",
        )
    })?;
    let win = crate::backend::WindowInfo {
        element: window,
        app,
        title: String::new(),
    };
    super::background::in_key_window(&win, true, || {
        let actions = el.action_names();
        super::action_safety::preflight(el, "AXPress", actions.as_deref().unwrap_or_default())?;
        if read(el)?.as_ref().and_then(display).as_deref() == Some(wanted) {
            return Ok(());
        }
        let menu_child = || {
            el.element_list("AXChildren", 64)
                .ok()?
                .0
                .into_iter()
                .find(|child| {
                    text(&child.attribute("AXRole").ok().flatten()).as_deref() == Some("AXMenu")
                })
        };
        let shown = || {
            el.element_attribute("AXShownMenuUIElement")
                .ok()
                .flatten()
                .or_else(|| menu_child().filter(super::open_menu))
        };
        if shown().is_some()
            || super::flag(&el.attribute("AXExpanded").ok().flatten()) == Some(true)
        {
            return Err(BackendError::failed(
                "the popup is already open; let its owner finish or close it",
            ));
        }
        use crate::backend::Backend;
        let opened_before = super::MacBackend.open_menus(&win).ok();
        let chromium = super::background::is_chromium(pid);
        let closed_children = if chromium {
            el.element_list("AXChildren", 0).ok().map(|(_, n)| n)
        } else {
            None
        };
        let actions = actions.map_err(|e| backend_error(e, "reading popup actions"))?;
        let action = ["AXPress", "AXShowMenu"]
            .into_iter()
            .find(|wanted| actions.iter().any(|a| a == wanted))
            .ok_or_else(|| {
                BackendError::unsupported("the popup offers neither AXPress nor AXShowMenu")
            })?;
        el.perform(action)
            .map_err(|e| backend_error(e, "opening the popup"))?;
        let deadline = Instant::now() + READBACK;
        let menu = loop {
            if let Some(menu) = shown()
                .or_else(|| {
                    menu_child()
                        .filter(|menu| menu.element_list("AXChildren", 1).is_ok_and(|(_, n)| n > 0))
                })
                .or_else(|| {
                    let before = opened_before.as_ref()?;
                    let mut fresh = super::MacBackend
                        .open_menus(&win)
                        .ok()?
                        .into_iter()
                        .filter(|menu| !before.contains(menu));
                    let menu = fresh.next()?;
                    fresh.next().is_none().then_some(menu)
                })
            {
                break menu;
            }
            if chromium
                && el
                    .element_list("AXChildren", 0)
                    .is_ok_and(|(_, n)| closed_children.is_some_and(|closed| n > closed))
            {
                // Blink can publish the newly opened options directly under the select.
                break el.clone();
            }
            if Instant::now() >= deadline {
                return Err(BackendError::failed(if chromium {
                    "the browser did not expose selectable menu items; inspect the window, then use a takeover click and arrow keys/Return if needed, and verify the selected value"
                } else {
                    "opening the popup did not expose a selectable menu; inspect the window before retrying"
                }));
            }
            std::thread::sleep(Duration::from_millis(15));
        };
        let result = choose_popup_item(&menu, wanted, pid);
        // The process-local focus guard backs this up with Escape when AXCancel is ignored.
        if menu != *el {
            let _ = menu.perform("AXCancel");
        }
        result?;
        let deadline = Instant::now() + READBACK;
        loop {
            let value = read(el)?;
            if value.as_ref().and_then(display).as_deref() == Some(wanted) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(BackendError::failed(format!(
                    "the option was pressed but the popup reads {}",
                    describe(value.as_ref())
                )));
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    })
}

fn choose_popup_item(menu: &AxElement, wanted: &str, pid: u32) -> BackendResult<()> {
    if menu.pid() != Some(pid) {
        return Err(BackendError::unsupported(
            "the popup menu belongs to another process",
        ));
    }
    let (items, total) = menu
        .element_list("AXChildren", 2000)
        .map_err(|e| backend_error(e, "listing popup options"))?;
    if total != items.len() {
        return Err(BackendError::failed(
            "the complete list of popup options could not be read",
        ));
    }
    let mut options = Vec::new();
    let mut matches = Vec::new();
    for item in items {
        if item.pid() != Some(pid) {
            continue;
        }
        let fields = item
            .attributes(&[
                "AXRole",
                "AXTitle",
                "AXDescription",
                "AXEnabled",
                "AXSubrole",
            ])
            .map_err(|e| backend_error(e, "reading a popup option"))?;
        if !matches!(
            text(&fields[0]).as_deref(),
            Some("AXMenuItem" | "AXOption" | "AXStaticText")
        ) {
            continue;
        }
        if text(&fields[4]).as_deref() == Some("AXSecureTextField") {
            continue;
        }
        let title = fields[1..=2]
            .iter()
            .find_map(|entry| super::non_empty(text(entry)))
            .or_else(|| super::non_empty(text(&item.attribute("AXValue").ok().flatten())));
        if let Some(title) = title {
            if title == wanted {
                matches.push((item, super::flag(&fields[3]) != Some(false)));
            }
            options.push(title);
        }
    }
    match matches.as_slice() {
        [(item, true)] => item
            .perform("AXPress")
            .map_err(|e| backend_error(e, "choosing the popup option")),
        [_] => Err(BackendError::failed(
            "the requested popup option is disabled",
        )),
        _ => Err(BackendError::failed(format!(
            "expected one exact popup option named {wanted:?}; options: {}",
            options.join(", ")
        ))),
    }
}

const CF_EPOCH: i64 = 978_307_200;

fn local(seconds: i64) -> Option<libc::tm> {
    let mut out = std::mem::MaybeUninit::uninit();
    // SAFETY: localtime_r fills a tm on success and does not retain either pointer.
    unsafe { (!libc::localtime_r(&seconds, out.as_mut_ptr()).is_null()).then(|| out.assume_init()) }
}

fn date_string(date: &CFDate) -> Option<String> {
    let tm = local(date.abs_time().floor() as i64 + CF_EPOCH)?;
    let offset = tm.tm_gmtoff;
    let (hours, minutes) = (offset.abs() / 3600, offset.abs() / 60 % 60);
    Some(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{}{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec,
        if offset < 0 { '-' } else { '+' },
        hours,
        minutes
    ))
}

fn date_error(date: &CFDate) -> BackendError {
    BackendError::failed(format!("use YYYY-MM-DD, YYYY-MM-DDTHH:MM[:SS], or append Z / ±HH:MM; ambiguous or skipped local times need an explicit offset (current: {})", date_string(date).unwrap_or_else(|| "unknown".into())))
}

fn parse_date(s: &str, current: &CFDate) -> Option<f64> {
    let s = s.as_bytes();
    let number = |a, b| -> Option<i32> {
        let raw: &[u8] = s.get(a..b)?;
        raw.iter().try_fold(0, |n, v| {
            v.is_ascii_digit().then(|| n * 10 + i32::from(v - b'0'))
        })
    };
    if s.get(4) != Some(&b'-') || s.get(7) != Some(&b'-') {
        return None;
    }
    let mut sec = 0;
    let (hour, min, offset) = if s.len() == 10 {
        let old = local(current.abs_time().floor() as i64 + CF_EPOCH)?;
        sec = old.tm_sec;
        (old.tm_hour, old.tm_min, None)
    } else {
        if s.get(10) != Some(&b'T') || s.get(13) != Some(&b':') {
            return None;
        }
        let mut at = 16;
        if s.get(at) == Some(&b':') {
            sec = number(17, 19)?;
            at = 19;
        }
        let offset = match s.get(at..)? {
            [] => None,
            [b'Z'] => Some(0),
            [sign @ (b'+' | b'-'), _, _, b':', _, _] => {
                let (h, m) = (number(at + 1, at + 3)?, number(at + 4, at + 6)?);
                if h > 23 || m > 59 {
                    return None;
                }
                Some(i64::from(h * 3600 + m * 60) * if *sign == b'-' { -1 } else { 1 })
            }
            _ => return None,
        };
        (number(11, 13)?, number(14, 16)?, offset)
    };
    // SAFETY: libc's tm is a C structure with integer fields and a nullable zone pointer.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = number(0, 4)? - 1900;
    tm.tm_mon = number(5, 7)? - 1;
    tm.tm_mday = number(8, 10)?;
    tm.tm_hour = hour;
    tm.tm_min = min;
    tm.tm_sec = sec;
    let fields = |t: &libc::tm| {
        [
            t.tm_year, t.tm_mon, t.tm_mday, t.tm_hour, t.tm_min, t.tm_sec,
        ]
    };
    let wanted = fields(&tm);
    let seconds = if let Some(offset) = offset {
        // SAFETY: timegm updates only the supplied tm.
        let seconds = unsafe { libc::timegm(&mut tm) };
        if fields(&tm) != wanted {
            return None;
        }
        seconds - offset
    } else {
        let mut valid = None;
        for dst in [0, 1] {
            let mut candidate = tm;
            candidate.tm_isdst = dst;
            // SAFETY: mktime updates only the supplied tm.
            let seconds = unsafe { libc::mktime(&mut candidate) };
            if local(seconds).is_some_and(|t| fields(&t) == wanted) {
                if valid.is_some_and(|earlier| earlier != seconds) {
                    return None;
                }
                valid = Some(seconds);
            }
        }
        valid?
    };
    Some((seconds - CF_EPOCH) as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secure_edit_refuses_web_owner_before_writing() {
        let mut wrote = false;
        let result = secure_edit(
            || Err(BackendError::unsupported("web owner")),
            || {
                wrote = true;
                Ok(())
            },
        );
        assert!(!wrote, "an AX password write reached a web field");
        assert!(result.unwrap_err().preflight.unwrap().contains("type"));
    }

    #[test]
    fn explicit_offsets_and_invalid_calendar_dates() {
        let old = CFDate::new(0.0);
        assert_eq!(parse_date("2001-01-01T09:30+09:30", &old), Some(0.0));
        assert_eq!(parse_date("2001-01-01T00:00:07Z", &old), Some(7.0));
        assert_eq!(parse_date("2001-02-29T00:00Z", &old), None);
        assert_eq!(parse_date("2001-01-01T00:00+09:70", &old), None);
    }
}
