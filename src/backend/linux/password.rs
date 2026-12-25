//! Bounded discovery of secure AT-SPI fields for synthetic keyboard input.

use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};

use crate::backend::linux::atspi::{backend_error, state, AtspiRef, Bus, BusResult};
use crate::backend::takeover::{TakeoverError, TakeoverErrorKind as Kind};
use crate::backend::ErrorKind;
use crate::roles::normalize_atspi_role;

const PASSWORD_SCAN_NODES: usize = 3000;
const PASSWORD_SCAN_BUDGET: Duration = Duration::from_millis(1500);
pub(super) const PASSWORD_RESCAN: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PasswordCheck {
    Focused,
    WrongRecipient,
    Disappeared,
    TimedOut,
    NodeLimit,
    QueryFailed,
}

impl From<PasswordCheck> for TakeoverError {
    fn from(reason: PasswordCheck) -> Self {
        let detail = match reason {
            PasswordCheck::Focused => {
                return Self::new(
                    Kind::SecureField,
                    "the focused element is a password field; nothing was sent",
                )
            }
            PasswordCheck::WrongRecipient => {
                return Self::new(
                    Kind::SecureField,
                    "the explicitly targeted password field does not have keyboard focus; nothing was sent",
                )
            }
            PasswordCheck::Disappeared => {
                "accessibility elements disappeared during the password field check"
            }
            PasswordCheck::TimedOut => "the password field check timed out",
            PasswordCheck::NodeLimit => "the focused window has too many accessibility elements to check for password fields",
            PasswordCheck::QueryFailed => "an accessibility query failed during the password field check",
        };
        Self::new(
            Kind::SecureInput,
            format!("{detail}; no keyboard input was sent"),
        )
    }
}

fn classify(error: &zbus::Error) -> PasswordCheck {
    if matches!(error, zbus::Error::MethodError(name, _, _)
    if matches!(
        name.as_str(),
        // GTK 4 reports a vanished object as UnknownMethod, with a translated message.
        "org.freedesktop.DBus.Error.UnknownObject" | "org.freedesktop.DBus.Error.UnknownMethod"
    )) {
        PasswordCheck::Disappeared
    } else if backend_error(error, "checking for password fields").kind == ErrorKind::Busy {
        PasswordCheck::TimedOut
    } else {
        PasswordCheck::QueryFailed
    }
}

#[derive(Default)]
pub(super) struct PasswordScan {
    fields: Vec<AtspiRef>,
    failure: Option<PasswordCheck>,
}

impl PasswordScan {
    pub(super) fn has_fields(&self) -> bool {
        !self.fields.is_empty()
    }
    pub(super) fn check_focus(&self, bus: &Bus) -> Result<(), PasswordCheck> {
        self.check_focus_before(bus, Instant::now() + PASSWORD_SCAN_BUDGET)
    }

    fn check_focus_before(&self, bus: &Bus, deadline: Instant) -> Result<(), PasswordCheck> {
        self.check_with(|field| bus.state_before(field, deadline))
    }

    fn check_with(
        &self,
        mut read: impl FnMut(&AtspiRef) -> BusResult<Vec<u32>>,
    ) -> Result<(), PasswordCheck> {
        if let Some(reason) = self.failure {
            return Err(reason);
        }
        let mut explicit_focus = false;
        for field in &self.fields {
            let words = read(field).map_err(|err| classify(&err))?;
            if state::has(&words, state::FOCUSED) {
                if crate::policy::secure_recipient(field) == Some(true) {
                    explicit_focus = true;
                } else {
                    return Err(PasswordCheck::Focused);
                }
            }
        }
        if crate::policy::has_secure_recipient::<AtspiRef>() && !explicit_focus {
            Err(PasswordCheck::WrongRecipient)
        } else {
            Ok(())
        }
    }
}

/// Cache discovery, never focus. A live field check is required even for a cache
/// hit. Structural notifications invalidate it before the TTL where available.
#[derive(Default)]
pub(super) struct PasswordCache(Option<CachedScan>);

struct CachedScan {
    at: Instant,
    position: Option<crate::backend::Position>,
    scan: PasswordScan,
}

impl PasswordCache {
    pub(super) fn check(
        &mut self, bus: &Bus, root: &AtspiRef, reuse_empty: bool,
    ) -> Result<&PasswordScan, PasswordCheck> {
        let cached = self.0.as_mut().and_then(|entry| {
            if entry.at.elapsed() >= PASSWORD_RESCAN || (!reuse_empty && !entry.scan.has_fields()) {
                return None;
            }
            if let Some(position) = entry.position {
                let (changes, current) = bus.changes(root, position)?;
                if !changes.is_empty() {
                    return None;
                }
                entry.position = Some(current);
            }
            let result = entry.scan.check_focus(bus);
            (result != Err(PasswordCheck::Disappeared)).then_some(result)
        });
        if let Some(result) = cached {
            result?;
        } else {
            let position = bus.follow(root);
            let (scan, result) = scan_password_fields(bus, root);
            self.0 = Some(CachedScan { at: Instant::now(), position, scan });
            result?;
        }
        Ok(&self.0.as_ref().expect("password scan was prepared").scan)
    }
}

type Node = (BusResult<String>, BusResult<Vec<AtspiRef>>);

pub(super) fn scan_password_fields(
    bus: &Bus,
    root: &AtspiRef,
) -> (PasswordScan, Result<(), PasswordCheck>) {
    let deadline = Instant::now() + PASSWORD_SCAN_BUDGET;
    scan_checked(
        root,
        deadline,
        |batch, deadline| bus.password_scan_batch(batch, deadline),
        |scan| scan.check_focus_before(bus, deadline),
    )
}

fn scan_checked(
    root: &AtspiRef,
    deadline: Instant,
    mut read: impl FnMut(&[AtspiRef], Instant) -> Vec<Option<Node>>,
    mut check: impl FnMut(&PasswordScan) -> Result<(), PasswordCheck>,
) -> (PasswordScan, Result<(), PasswordCheck>) {
    let mut scan = scan_once(root, deadline, &mut read);
    let mut result = check(&scan);
    if result == Err(PasswordCheck::Disappeared) {
        // A fresh root read also discovers any replacement subtree.
        scan = scan_once(root, deadline, &mut read);
        result = check(&scan);
    }
    (scan, result)
}

fn scan_once(
    root: &AtspiRef,
    deadline: Instant,
    read: &mut impl FnMut(&[AtspiRef], Instant) -> Vec<Option<Node>>,
) -> PasswordScan {
    let mut fields = Vec::new();
    let mut seen = HashSet::from([root.clone()]);
    let mut queue = VecDeque::from([root.clone()]);
    let mut batch = Vec::new();
    let mut visited = 0;
    let mut failure = None;
    while !queue.is_empty() && failure.is_none() {
        if Instant::now() >= deadline {
            failure = Some(PasswordCheck::TimedOut);
            break;
        }
        if visited == PASSWORD_SCAN_NODES {
            failure = Some(PasswordCheck::NodeLimit);
            break;
        }
        let len = queue.len().min(32).min(PASSWORD_SCAN_NODES - visited);
        batch.extend(queue.drain(..len));
        visited += len;
        let results = read(&batch, deadline);
        for (element, result) in batch.drain(..).zip(results) {
            let Some((role, children)) = result else {
                failure = Some(PasswordCheck::TimedOut);
                continue;
            };
            match role {
                Ok(role) if normalize_atspi_role(&role, false) == "securetextfield" => {
                    fields.push(element);
                }
                Err(error) => record_failure(&mut failure, classify(&error)),
                _ => (),
            }
            match children {
                Ok(children) => {
                    for child in children {
                        if seen.insert(child.clone()) {
                            queue.push_back(child);
                        }
                    }
                }
                Err(error) => record_failure(&mut failure, classify(&error)),
            }
        }
    }
    PasswordScan { fields, failure }
}

fn record_failure(first: &mut Option<PasswordCheck>, next: PasswordCheck) {
    // Only a batch containing no other error is safe to retry as a disappearance.
    if first.is_none()
        || *first == Some(PasswordCheck::Disappeared)
        || next == PasswordCheck::TimedOut
    {
        *first = Some(next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(
        root: &AtspiRef,
        deadline: Instant,
        read: impl FnMut(&[AtspiRef], Instant) -> Vec<Option<Node>>,
    ) -> PasswordScan {
        scan_checked(root, deadline, read, |scan| {
            scan.failure.map_or(Ok(()), Err)
        })
        .0
    }

    fn error(name: &'static str) -> zbus::Error {
        zbus::Error::MethodError(
            name.try_into().unwrap(),
            None,
            zbus::Message::method_call("/gone", "GetRoleName")
                .unwrap()
                .build(&())
                .unwrap(),
        )
    }

    #[test]
    fn a_disappearing_child_does_not_hide_its_secure_replacement() {
        let root = AtspiRef::new(":1.42", "/window");
        let gone = AtspiRef::new(":1.42", "/gone");
        let secure = AtspiRef::new(":1.42", "/replacement");
        let mut root_reads = 0;
        let result = scan(&root, Instant::now() + PASSWORD_SCAN_BUDGET, |batch, _| {
            batch
                .iter()
                .map(|node| {
                    Some(if node == &root {
                        root_reads += 1;
                        let child = if root_reads == 1 { &gone } else { &secure };
                        (Ok("frame".into()), Ok(vec![child.clone()]))
                    } else if node == &gone {
                        let gone = || error("org.freedesktop.DBus.Error.UnknownObject");
                        (Err(gone()), Err(gone()))
                    } else if node == &secure {
                        (Ok("password text".into()), Ok(Vec::new()))
                    } else {
                        panic!("unexpected object {node:?}");
                    })
                })
                .collect()
        });
        assert_eq!(
            result.check_with(|field| {
                assert_eq!(field, &secure);
                Ok(vec![1 << state::FOCUSED])
            }),
            Err(PasswordCheck::Focused)
        );
    }

    #[test]
    fn gtk4_missing_object_gets_one_fresh_scan() {
        let root = AtspiRef::new(":1.42", "/window");
        let gone = AtspiRef::new(":1.42", "/gone");
        for (detail, persists) in [
            ("Object does not exist at path “/gone”", false),
            ("Object does not exist at path “/gone”", true),
            (
                "No such interface “org.a11y.atspi.Accessible” on object at path /gone",
                false,
            ),
            (
                "No such interface “org.a11y.atspi.Accessible” on object at path /gone",
                true,
            ),
            ("“/gone” 경로에 오브젝트가 없습니다", false),
            ("“/gone” 경로에 오브젝트가 없습니다", true),
        ] {
            let mut root_reads = 0;
            let result = scan(&root, Instant::now() + PASSWORD_SCAN_BUDGET, |batch, _| {
                let node = &batch[0];
                vec![Some(if node == &root {
                    root_reads += 1;
                    let children = if root_reads == 1 || persists {
                        vec![gone.clone()]
                    } else {
                        Vec::new()
                    };
                    (Ok("frame".into()), Ok(children))
                } else {
                    let missing = || match error("org.freedesktop.DBus.Error.UnknownMethod") {
                        zbus::Error::MethodError(name, _, reply) => {
                            zbus::Error::MethodError(name, Some(detail.into()), reply)
                        }
                        _ => unreachable!(),
                    };
                    (Err(missing()), Err(missing()))
                })]
            });
            let expected = if persists {
                Err(PasswordCheck::Disappeared)
            } else {
                Ok(())
            };
            assert_eq!(result.check_with(|_| unreachable!()), expected);
            assert_eq!(root_reads, 2);
        }
    }

    #[test]
    fn disappearing_objects_do_not_mask_other_errors_in_the_same_batch() {
        let root = AtspiRef::new(":1.42", "/window");
        for (name, reason) in [
            (
                "org.freedesktop.DBus.Error.TimedOut",
                PasswordCheck::TimedOut,
            ),
            (
                "org.freedesktop.DBus.Error.Disconnected",
                PasswordCheck::QueryFailed,
            ),
        ] {
            let mut calls = 0;
            let result = scan(&root, Instant::now() + PASSWORD_SCAN_BUDGET, |_, _| {
                calls += 1;
                vec![Some((
                    Err(error("org.freedesktop.DBus.Error.UnknownObject")),
                    Err(error(name)),
                ))]
            });
            assert_eq!(result.check_with(|_| unreachable!()), Err(reason));
            assert_eq!(calls, 1);
        }
    }

    #[test]
    fn a_password_field_state_timeout_cannot_authorize_input() {
        let scan = PasswordScan {
            fields: vec![AtspiRef::new(":1.42", "/password")],
            failure: None,
        };
        assert_eq!(
            scan.check_with(|_| Err(error("org.freedesktop.DBus.Error.NoReply"))),
            Err(PasswordCheck::TimedOut)
        );
    }

    #[test]
    fn a_probe_that_never_replies_cannot_authorize_input() {
        let root = AtspiRef::new(":1.42", "/window");
        let result = scan(&root, Instant::now() + PASSWORD_SCAN_BUDGET, |_, _| {
            vec![None]
        });
        assert_eq!(
            result.check_with(|_| panic!("no field was authorized")),
            Err(PasswordCheck::TimedOut)
        );
    }
}
