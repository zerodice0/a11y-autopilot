//! Safety policy: applications this server refuses to observe or operate.
//!
//! Password managers and OS credential prompts are off limits for every tool,
//! regardless of what the caller asks. Secure text fields inside other apps are
//! handled by the backends (their value is never read) and by the engine (they
//! are never written).

use crate::backend::AppInfo;

/// Reason text used in errors for a refused app.
pub const FORBIDDEN_REASON: &str =
    "password managers and system security prompts cannot be observed or operated";

/// Lower-case bundle identifier prefixes.
const BUNDLE_PREFIXES: &[&str] = &[
    "com.apple.passwords",
    "com.apple.keychainaccess",
    "com.apple.securityagent",
    "com.apple.localauthentication",
    "com.1password.",
    "com.agilebits.",
    "com.bitwarden.",
    "org.keepassxc.",
    "org.keepassx.",
    "com.lastpass.",
    "com.dashlane.",
    "in.sinew.enpass",
    "com.nordsec.nordpass",
    "com.keepersecurity.",
    "com.roboform.",
    "com.markmcguill.strongbox",
];

/// Lower-case names that must match a whole name (short or ambiguous words).
const EXACT_NAMES: &[&str] = &[
    "passwords",
    "암호",
    "keychain access",
    "키체인 접근",
    "seahorse",
    "secrets",
];

/// Lower-case fragments that mark a process or app name as forbidden.
const NAME_FRAGMENTS: &[&str] = &[
    "securityagent",
    "1password",
    "bitwarden",
    "keepass",
    "lastpass",
    "dashlane",
    "nordpass",
    "enpass",
    "polkit",
    "kwallet",
    "pinentry",
    "gnome-keyring",
    "gcr-prompter",
    "askpass",
    "authentication-agent",
];

/// Returns why `app` is off limits, or `None` when it may be used.
pub fn forbidden_reason(app: &AppInfo) -> Option<&'static str> {
    if let Some(bundle) = app.bundle_id.as_deref() {
        let b = bundle.to_lowercase();
        if BUNDLE_PREFIXES.iter().any(|p| b.starts_with(p)) {
            return Some(FORBIDDEN_REASON);
        }
    }
    let names = std::iter::once(app.name.as_str())
        .chain(std::iter::once(app.process.as_str()))
        .chain(app.aliases.iter().map(String::as_str));
    for name in names {
        let n = name.trim().to_lowercase();
        if n.is_empty() {
            continue;
        }
        if EXACT_NAMES.contains(&n.as_str()) || NAME_FRAGMENTS.iter().any(|f| n.contains(f)) {
            return Some(FORBIDDEN_REASON);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(name: &str, bundle: Option<&str>, process: &str) -> AppInfo {
        AppInfo {
            name: name.into(),
            bundle_id: bundle.map(Into::into),
            process: process.into(),
            pid: 1,
            aliases: Vec::new(),
            handle: String::new(),
        }
    }

    #[test]
    fn password_managers_and_prompts_are_refused() {
        assert!(forbidden_reason(&app("암호", Some("com.apple.Passwords"), "Passwords")).is_some());
        assert!(forbidden_reason(&app(
            "1Password",
            Some("com.1password.1password"),
            "1Password"
        ))
        .is_some());
        assert!(forbidden_reason(&app(
            "Bitwarden",
            Some("com.bitwarden.desktop"),
            "Bitwarden"
        ))
        .is_some());
        assert!(forbidden_reason(&app(
            "KeePassXC",
            Some("org.keepassxc.keepassxc"),
            "KeePassXC"
        ))
        .is_some());
        assert!(forbidden_reason(&app(
            "Keychain Access",
            Some("com.apple.keychainaccess"),
            "Keychain Access"
        ))
        .is_some());
        assert!(forbidden_reason(&app(
            "SecurityAgent",
            Some("com.apple.SecurityAgent"),
            "SecurityAgent"
        ))
        .is_some());
        assert!(forbidden_reason(&app(
            "polkit-kde-authentication-agent-1",
            None,
            "polkit-kde-authentication-agent-1"
        ))
        .is_some());
        assert!(forbidden_reason(&app("KWalletManager", None, "kwalletmanager5")).is_some());
        assert!(forbidden_reason(&app("pinentry", None, "pinentry-qt")).is_some());
    }

    #[test]
    fn ordinary_apps_are_allowed() {
        assert!(
            forbidden_reason(&app("계산기", Some("com.apple.calculator"), "Calculator")).is_none()
        );
        assert!(forbidden_reason(&app("Finder", Some("com.apple.finder"), "Finder")).is_none());
        assert!(forbidden_reason(&app("python3", None, "python3.14")).is_none());
        assert!(forbidden_reason(&app("Password Generator Tool", None, "pwgen-gui")).is_none());
    }
}
