use super::ax::{text, AxElement};
use crate::backend::{AppInfo, TakeoverError};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum RemoteScreen {
    #[default]
    None,
    ScreenSharing,
    Mirroring,
}

impl RemoteScreen {
    pub fn for_app(app: &AppInfo) -> Self {
        match app.app_id() {
            "com.apple.ScreenSharing" | "com.apple.screensharing" => Self::ScreenSharing,
            "com.apple.ScreenContinuity" | "com.apple.iphonemirroring" => Self::Mirroring,
            _ => Self::None,
        }
    }

    pub fn check(self, window: &AxElement) -> Result<(), TakeoverError> {
        if self != Self::Mirroring {
            return Ok(());
        }
        let mut pending = vec![(window.clone(), 0)];
        for _ in 0..64 {
            let Some((element, depth)) = pending.pop() else {
                break;
            };
            if element.pid() != window.pid() {
                continue;
            }
            let fields = element
                .attributes(&["AXRole", "AXTitle", "AXDescription"])
                .unwrap_or_default();
            let role = fields.first().and_then(text);
            if !matches!(
                role.as_deref(),
                Some("AXButton" | "AXTextField" | "AXSecureTextField")
            ) {
                let mut labels = fields.iter().skip(1).filter_map(text).collect::<Vec<_>>();
                if role.as_deref() == Some("AXStaticText") {
                    if let Ok(value) = element.attribute("AXValue") {
                        labels.extend(text(&value));
                    }
                }
                if let Some(message) = labels.iter().find(|s| {
                    matches!(
                        s.as_str(),
                        "Connection Paused" | "iPhone in Use" | "Timed Out"
                    )
                }) {
                    return Err(TakeoverError::failed(format!("iPhone Mirroring shows {message:?}; use the connection screen's accessible buttons; nothing was sent")));
                }
            }
            if depth < 6 && !matches!(role.as_deref(), Some("AXWebArea" | "AXButton")) {
                if let Ok((children, _)) = element.element_list("AXChildren", 32) {
                    pending.extend(children.into_iter().rev().map(|e| (e, depth + 1)));
                }
            }
        }
        Ok(())
    }
}
