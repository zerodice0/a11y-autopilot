//! Which tabs the browser tools refuse.
//!
//! Two kinds of tab are off limits. Chrome itself does not let an extension
//! debug internal pages (`chrome://`, other extensions' pages, the Web Store),
//! so those are restricted: the tools say so instead of trying and failing.
//! Web apps of password managers are forbidden for the same reason the desktop
//! tools refuse password manager apps: a model has no business reading or
//! operating them. Forbidden tabs are left out of `browser_tabs`.

use crate::engine::ToolError;
use crate::safety::FORBIDDEN_REASON;

/// Why Chrome cannot attach to a tab with this URL, if it cannot.
pub fn restricted_reason(url: &str) -> Option<&'static str> {
    const REASON: &str = "Chrome does not let extensions debug its internal pages, other extensions' pages, view-source pages or the Chrome Web Store";
    let lower = url.trim().to_lowercase();
    const SCHEMES: &[&str] = &[
        "chrome:",
        "chrome-extension:",
        "chrome-untrusted:",
        "chrome-search:",
        "chrome-error:",
        "chrome-devtools:",
        "devtools:",
        "view-source:",
        "edge:",
        "brave:",
        "opera:",
    ];
    if SCHEMES.iter().any(|s| lower.starts_with(s)) {
        return Some(REASON);
    }
    let (host, path) = split_url(&lower)?;
    if host == "chromewebstore.google.com"
        || (host == "chrome.google.com" && path.starts_with("/webstore"))
    {
        return Some(REASON);
    }
    None
}

/// Domains of password manager web apps. A host is forbidden when it is one of
/// these or a subdomain of one.
const PASSWORD_MANAGER_DOMAINS: &[&str] = &[
    "bitwarden.com",
    "bitwarden.eu",
    "1password.com",
    "1password.eu",
    "1password.ca",
    "lastpass.com",
    "dashlane.com",
    "keepersecurity.com",
    "keepersecurity.eu",
    "nordpass.com",
    "enpass.io",
    "roboform.com",
    "passwords.google.com",
    "pass.proton.me",
];

/// Why the tools refuse a tab with this URL, if they do.
pub fn forbidden_reason(url: &str) -> Option<&'static str> {
    let lower = url.trim().to_lowercase();
    let (host, _) = split_url(&lower)?;
    PASSWORD_MANAGER_DOMAINS
        .iter()
        .any(|d| host == *d || host.strip_suffix(d).is_some_and(|p| p.ends_with('.')))
        .then_some(FORBIDDEN_REASON)
}

/// Refuses to show a page that was just read when the tab has moved to a
/// forbidden web app since it was chosen.
pub fn check_page(url: &str) -> Result<(), String> {
    match forbidden_reason(url) {
        Some(reason) => Err(format!("the tab has moved to a page that is off limits: {reason}")),
        None => Ok(()),
    }
}

/// The host of an `http(s)`-style URL, without credentials and port, and the
/// rest of the URL after it (starting at its `/`, `?` or `#`, or empty).
fn split_url(url: &str) -> Option<(&str, &str)> {
    let rest = url.split_once("://")?.1;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    let host = authority.rsplit('@').next()?;
    let host = if host.starts_with('[') {
        host.split_once(']')
            .map(|(h, _)| h.trim_start_matches('['))?
    } else {
        host.split(':').next()?
    };
    // A name with a dot at its end is the same host.
    let host = host.strip_suffix('.').unwrap_or(host);
    (!host.is_empty()).then_some((host, path))
}

/// Why a page may not be opened in a new tab, if it may not.
pub fn check_new_page(url: &str) -> Result<(), ToolError> {
    let web = |scheme: &str| url.get(..scheme.len()).is_some_and(|s| s.eq_ignore_ascii_case(scheme));
    if !web("http://") && !web("https://") {
        return Err(ToolError::new("invalid_arguments", "url: expected an address that starts with http:// or https://"));
    }
    let authority = url.split(['/', '\\', '?', '#']).nth(2).unwrap_or_default();
    if authority.contains('@') {
        return Err(ToolError::new(
            "invalid_arguments",
            "url: must not hold a user name or a password; open the page without them and let the user sign in",
        ));
    }
    if let Some(reason) = forbidden_reason(url) {
        return Err(ToolError::new("forbidden_tab", format!("url {url:?}: {reason}; nothing was opened")));
    }
    match restricted_reason(url) {
        Some(reason) => Err(ToolError::new("restricted_tab", format!("url {url:?}: {reason}; nothing was opened"))),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chrome_internal_pages_and_the_web_store_are_restricted() {
        for url in [
            "chrome://extensions/",
            "chrome-extension://abcdefghijklmnopabcdefghijklmnop/page.html",
            "view-source:https://example.com/",
            "devtools://devtools/bundled/inspector.html",
            "https://chromewebstore.google.com/detail/x",
            "https://chrome.google.com/webstore/category/extensions",
            "CHROME://settings",
        ] {
            assert!(restricted_reason(url).is_some(), "{url}");
        }
        for url in [
            "https://example.com/",
            "http://127.0.0.1:8765/",
            "about:blank",
            "https://chrome.google.com/other",
            "file:///tmp/x.html",
        ] {
            assert!(restricted_reason(url).is_none(), "{url}");
        }
    }

    #[test]
    fn password_manager_web_apps_are_forbidden_with_their_subdomains() {
        for url in [
            "https://vault.bitwarden.com/#/vault",
            "https://my.1password.com/",
            "https://LastPass.com/",
            "https://user@passwords.google.com:443/",
            "https://pass.proton.me/",
            "https://vault.bitwarden.com./",
        ] {
            assert!(forbidden_reason(url).is_some(), "{url}");
        }
        for url in [
            "https://example.com/bitwarden.com",
            "https://notbitwarden.com/",
            "https://bitwarden.com.evil.example/",
            "https://mail.proton.me/",
            "https://example.com/?next=https://lastpass.com/",
            "about:blank",
            "chrome://settings/passwords",
        ] {
            assert!(forbidden_reason(url).is_none(), "{url}");
        }
    }

    #[test]
    fn only_web_pages_without_credentials_may_be_opened() {
        let code = |url| check_new_page(url).err().map(|e| e.code);
        for url in ["https://example.com/a?mail=me@example.com#x@y", "HTTP://127.0.0.1:8765/", "https://한글.example/"] {
            assert_eq!(code(url), None, "{url}");
        }
        for url in [
            "", "example.com", "file:///etc/passwd", "javascript:alert(1)", "about:blank", "chrome://settings", "https:/example.com",
            "https://user@example.com/", "https://user:pass@example.com/", "https://user@example.com",
        ] {
            assert_eq!(code(url), Some("invalid_arguments"), "{url}");
        }
        assert_eq!(code("https://my.1password.com/"), Some("forbidden_tab"));
        assert_eq!(code("https://chromewebstore.google.com/detail/x"), Some("restricted_tab"));
    }

    #[test]
    fn hosts_are_read_without_credentials_and_ports() {
        assert_eq!(
            split_url("https://u:p@a.example:8080/x?y#z"),
            Some(("a.example", "/x?y#z"))
        );
        assert_eq!(split_url("http://[::1]:80/"), Some(("::1", "/")));
        assert_eq!(split_url("https://a.example"), Some(("a.example", "")));
        assert_eq!(split_url("about:blank"), None);
        assert_eq!(split_url("https:///x"), None);
    }

    #[test]
    fn the_web_store_is_found_even_with_a_port() {
        assert!(restricted_reason("https://chrome.google.com:443/webstore/x").is_some());
    }
}
