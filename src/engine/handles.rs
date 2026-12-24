//! External window, element and screenshot handles share one process namespace.

#[cfg(target_os = "linux")]
use std::sync::OnceLock;

#[cfg(target_os = "linux")]
static PRIVATE: OnceLock<String> = OnceLock::new();

#[cfg(target_os = "linux")]
pub(crate) fn enter_private(generation: u64) {
    assert!(generation != 0);
    PRIVATE
        .set(format!("p{generation}"))
        .expect("one desktop per worker");
}

fn private_prefix() -> Option<&'static str> {
    #[cfg(target_os = "linux")]
    return PRIVATE.get().map(String::as_str);
    #[cfg(not(target_os = "linux"))]
    return None;
}

pub(crate) fn is_private() -> bool {
    private_prefix().is_some()
}

pub(super) fn format(kind: char, id: u32) -> String {
    if let Some(prefix) = private_prefix() {
        format!("{prefix}{kind}{id}")
    } else {
        format!("{kind}{id}")
    }
}

pub(super) fn parse(s: &str, kind: char) -> Option<u32> {
    let s = s.trim();
    let digits = if let Some(prefix) = private_prefix() {
        s.strip_prefix(prefix)?.strip_prefix(kind)?
    } else {
        s.strip_prefix([kind, kind.to_ascii_uppercase()])
            .unwrap_or(s)
    };
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok())
        .flatten()
}
