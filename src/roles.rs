//! Role vocabulary shared by every backend.
//!
//! Platform roles (`AXStaticText`, AT-SPI `push button`, ...) are folded into a
//! small lower-case vocabulary so that plans written against one platform read
//! the same on the other. Queries (`{role, name}`) are normalized with the same
//! function, so `AXButton`, `push button` and `button` all select buttons.

/// Lower-cases `raw`, drops separators and strips a leading `AX` that is
/// followed by an upper-case letter (`AXButton` -> `button`, `ax` stays).
fn canonical(raw: &str) -> String {
    let trimmed = raw.trim();
    let base = match trimmed.strip_prefix("AX") {
        Some(rest) if rest.chars().next().is_some_and(|c| c.is_ascii_uppercase()) => rest,
        _ => trimmed,
    };
    base.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// Canonical name -> normalized role, for names that differ between platforms.
const ALIASES: &[(&str, &str)] = &[
    ("pushbutton", "button"),
    ("label", "statictext"),
    ("static", "statictext"),
    ("text", "textfield"),
    ("entry", "textfield"),
    ("textbox", "textfield"),
    ("passwordtext", "securetextfield"),
    ("frame", "window"),
    ("panel", "group"),
    ("filler", "group"),
    ("grouping", "group"),
    ("section", "group"),
    ("scrollpane", "scrollarea"),
    ("pagetab", "tab"),
    ("pagetablist", "tabgroup"),
    ("tablecell", "cell"),
    ("tablerow", "row"),
    ("checkmenuitem", "menuitem"),
    ("radiomenuitem", "menuitem"),
    ("tearoffmenuitem", "menuitem"),
    ("popupmenu", "menu"),
    ("pushbuttonmenu", "popupbutton"),
    ("progressbar", "progressindicator"),
    ("listbox", "list"),
    ("documentframe", "document"),
    ("documentweb", "document"),
    ("documenttext", "document"),
    ("documentemail", "document"),
    ("documentspreadsheet", "document"),
    ("documentpresentation", "document"),
    ("icon", "image"),
    ("drawingarea", "canvas"),
    ("splitpane", "splitgroup"),
];

/// Normalizes a platform role name or a user supplied role query.
pub fn normalize_role(raw: &str) -> String {
    let c = canonical(raw);
    for (from, to) in ALIASES {
        if *from == c {
            return (*to).to_string();
        }
    }
    c
}

/// macOS: `AXRole` plus `AXSubrole` -> normalized role. Secure text fields are
/// distinguished by subrole because the role itself is `AXTextField`.
pub fn normalize_ax_role(role: &str, subrole: Option<&str>) -> String {
    if subrole == Some("AXSecureTextField") {
        return "securetextfield".to_string();
    }
    normalize_role(role)
}

/// Linux: AT-SPI role name (`GetRoleName`) -> normalized role. Multi-line text
/// widgets report the same role as single-line ones; the state tells them apart.
pub fn normalize_atspi_role(role_name: &str, multi_line: bool) -> String {
    let role = normalize_role(role_name);
    if role == "textfield" && multi_line {
        return "textarea".to_string();
    }
    role
}

/// Roles whose value (text, number, selection) is worth reading while walking a
/// tree. Reading the value costs one extra round trip per node on macOS, so
/// roles that never carry one are skipped by the cheap observe path.
pub fn role_carries_value(role: &str) -> bool {
    matches!(
        role,
        "statictext"
            | "textfield"
            | "textarea"
            | "combobox"
            | "popupbutton"
            | "slider"
            | "scrollbar"
            | "incrementor"
            | "stepper"
            | "spinbutton"
            | "progressindicator"
            | "levelindicator"
            | "checkbox"
            | "radiobutton"
            | "togglebutton"
            | "switch"
            | "tab"
            | "cell"
            | "row"
            | "datefield"
            | "colorwell"
            | "link"
            | "heading"
            | "menuitem"
            | "paragraph"
    )
}

/// Known leaf roles. On reusing a tree, count the children of every other
/// role, and of any element that already exposes children despite its role.
pub(crate) fn role_is_leaf(role: &str) -> bool {
    matches!(
        role,
        "button"
            | "checkbox"
            | "radiobutton"
            | "togglebutton"
            | "switch"
            | "statictext"
            | "textfield"
            | "textarea"
            | "securetextfield"
            | "image"
            | "separator"
            | "slider"
            | "progressindicator"
            | "levelindicator"
    )
}

/// Roles that expose an on/off/mixed state through their value.
pub fn role_is_checkable(role: &str) -> bool {
    matches!(
        role,
        "checkbox" | "radiobutton" | "togglebutton" | "switch" | "menuitem"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_roles_fold_to_one_vocabulary() {
        assert_eq!(normalize_role("AXButton"), "button");
        assert_eq!(normalize_role("push button"), "button");
        assert_eq!(normalize_role("Button"), "button");
        assert_eq!(normalize_role("AXStaticText"), "statictext");
        assert_eq!(normalize_role("label"), "statictext");
        assert_eq!(normalize_role("check box"), "checkbox");
        assert_eq!(normalize_role("AXCheckBox"), "checkbox");
        assert_eq!(normalize_role("frame"), "window");
        assert_eq!(normalize_role("AXWindow"), "window");
    }

    #[test]
    fn ax_prefix_only_strips_before_an_uppercase_letter() {
        assert_eq!(normalize_role("axis"), "axis");
        assert_eq!(normalize_role("AXis"), "axis");
        assert_eq!(normalize_role("AXGroup"), "group");
    }

    #[test]
    fn secure_fields_are_detected_by_subrole_or_role() {
        assert_eq!(
            normalize_ax_role("AXTextField", Some("AXSecureTextField")),
            "securetextfield"
        );
        assert_eq!(normalize_ax_role("AXTextField", None), "textfield");
        assert_eq!(
            normalize_atspi_role("password text", false),
            "securetextfield"
        );
    }

    #[test]
    fn multi_line_text_becomes_textarea() {
        assert_eq!(normalize_atspi_role("text", true), "textarea");
        assert_eq!(normalize_atspi_role("text", false), "textfield");
        assert_eq!(normalize_atspi_role("entry", false), "textfield");
    }
}
