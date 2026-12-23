//! Bounded discovery of secure AT-SPI fields for synthetic keyboard input.

use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};

use crate::backend::linux::atspi::{AtspiRef, Bus};
use crate::roles::normalize_atspi_role;

const PASSWORD_SCAN_NODES: usize = 3000;
const PASSWORD_SCAN_BUDGET: Duration = Duration::from_millis(1500);

pub struct PasswordScan {
    pub fields: Vec<AtspiRef>,
    /// False when some of the tree could not be read within the limits.
    pub complete: bool,
}

pub fn scan_password_fields(bus: &Bus, root: &AtspiRef) -> PasswordScan {
    let deadline = Instant::now() + PASSWORD_SCAN_BUDGET;
    let mut fields = Vec::new();
    let mut seen = HashSet::from([root.clone()]);
    let mut queue = VecDeque::from([root.clone()]);
    let mut visited = 0;
    while let Some(element) = queue.pop_front() {
        if visited >= PASSWORD_SCAN_NODES || Instant::now() >= deadline {
            return PasswordScan {
                fields,
                complete: false,
            };
        }
        visited += 1;
        let Ok((role, _)) = bus.role_and_state(&element) else {
            continue;
        };
        if normalize_atspi_role(&role, false) == "securetextfield" {
            fields.push(element.clone());
        }
        if let Ok(children) = bus.children(&element) {
            for child in children {
                if seen.insert(child.clone()) {
                    queue.push_back(child);
                }
            }
        }
    }
    PasswordScan {
        fields,
        complete: true,
    }
}
