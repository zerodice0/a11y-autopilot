//! Pending focus transitions (a guaranteed unsent action leaves the state unchanged):
//!
//! | Event | Pending evidence | Release |
//! |---|---|---|
//! | Click, drag, press, focus-changing key or text control | Possible; chained if another change is outstanding | Verified move, stable samples, or verified absence of password fields |
//! | Any of these while an older action is unresolved | Chained | The same ordinary focus for 250 ms, counted from its last move |
//! | Click or AX focus on a known ordinary editor | Explicit, unless an older action is unresolved | Matching live focus |
//! | Hit or focus a known secure field; observe secure focus | Secure, then Unverified with the observed field | Observe secure focus, then verify it moved away |
//! | Hit-test failure, bad sample, or ambiguous screen-to-window transfer | Unverified | Verified move from a known baseline |
//! | Activate or switch windows without pending evidence | Window | Verify the prepared window's focus or absence of password fields |
//! | Rebind with pending evidence | Save by window, or carry across screen-to-window | Retargeting alone does not release it |
//!
//! The engine checks pending evidence before programmatic focus for input and before
//! sending any keys, with background delivery already prepared. A typed Return can
//! also be confirmed by the same editor's exact count before and after insertion.

use std::borrow::Cow;

use super::*;
use crate::backend::{BackendResult, TextUnit};

const FOCUS_DEADLINE: Duration = Duration::from_millis(250);
const TEXT_LENGTH_DEADLINE: Duration = Duration::from_millis(25);
/// Overall wait when the focus keeps moving after several unverified actions.
const FOCUS_LIMIT: Duration = Duration::from_millis(750);
const PASSWORD_SCAN_LIMIT: usize = 3000;
const PASSWORD_SCAN_BUDGET: Duration = Duration::from_millis(1500);

pub(super) enum FocusRisk<E> {
    Possible,
    Unverified,
    Secure(E),
    Explicit(E),
    Window,
}

pub(super) struct PendingFocus<E> {
    risk: FocusRisk<E>,
    before: Option<Option<E>>,
    chained: bool,
}

impl<E> PendingFocus<E> {
    pub(super) fn after_secure_input(element: E, shifts_focus: bool) -> Self {
        Self {
            risk: FocusRisk::Unverified,
            before: Some(Some(element)),
            chained: shifts_focus,
        }
    }
}

pub(super) struct TypedEditor<E> {
    element: E,
    expected: usize,
    unit: TextUnit,
}

impl<E: Clone> TypedEditor<E> {
    pub(super) fn advance(&mut self, piece: &str) -> bool {
        let Some(next) = self.expected.checked_add(self.unit.of(piece)) else {
            return false;
        };
        self.expected = next;
        true
    }

    pub(super) fn before_return(&self) -> PendingFocus<E> {
        PendingFocus {
            risk: FocusRisk::Possible,
            before: Some(Some(self.element.clone())),
            chained: false,
        }
    }
}

fn secure_focus() -> Flow {
    unsent("secure_field", "keyboard focus after the previous action could not be verified as nonsecure; no key was sent")
}

#[derive(PartialEq, Eq)]
pub(super) struct FocusSnapshot<E> {
    active_window: Option<E>,
    target_window: E,
    target_focus: E,
}

impl<B: Backend> Engine<B> {
    fn keyboard_window<'a>(
        &self,
        ctx: &'a RunCtx<'_, B::Element>,
    ) -> BackendResult<Option<Cow<'a, WindowInfo<B::Element>>>> {
        match &ctx.current {
            Current::Window(_, window) => Ok(Some(Cow::Borrowed(window))),
            Current::Display(_) => self.backend.keyboard_window().map(|w| w.map(Cow::Owned)),
        }
    }

    pub(super) fn idle_focus(&self, ctx: &RunCtx<'_, B::Element>) -> Option<FocusSnapshot<B::Element>> {
        let active = self.backend.keyboard_window().ok()?;
        let window = match &ctx.current {
            Current::Window(_, window) => window,
            Current::Display(_) => active.as_ref()?,
        };
        Some(FocusSnapshot {
            active_window: active.as_ref().map(|w| w.element.clone()),
            target_window: window.element.clone(),
            target_focus: self.backend.focused_element(window).ok()??,
        })
    }

    /// A secure recipient must remain both focused and secure throughout a
    /// quiet interval if an earlier action might still move keyboard focus.
    pub(super) fn confirm_secure_focus(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        expected: &B::Element,
    ) -> Result<(), Flow> {
        let confirm_until = ctx.pending_focus.as_ref().map(|_| Instant::now() + FOCUS_DEADLINE);
        loop {
            self.check_stop(ctx)?;
            let sample = Instant::now();
            let verified = self.keyboard_window(ctx).ok().flatten().is_some_and(|window| {
                self.backend.focused_element(&window).is_ok_and(|focus| focus.as_ref() == Some(expected))
                    && self.read_node(expected, ReadOpts::IDENTITY)
                        .is_ok_and(|info| info.secure && !info.states.disabled && info.states.focused)
            });
            if !verified {
                return Err(unsent("secure_field", "keyboard focus could not be verified on the explicit password field; no key was sent"));
            }
            let Some(deadline) = confirm_until.filter(|deadline| sample < *deadline) else {
                ctx.pending_focus = None;
                return self.check_stop(ctx);
            };
            self.sleep_checked(ctx, deadline.saturating_duration_since(Instant::now()).min(self.cfg.poll_interval).min(Duration::from_millis(10)))?;
        }
    }

    pub(super) fn pointer_focus_risk(
        &self,
        ctx: &RunCtx<'_, B::Element>,
        point: &PreparedPoint<'_, B::Element>,
        x: f64,
        y: f64,
        click_focus: bool,
    ) -> FocusRisk<B::Element> {
        if !ctx.watch_focus {
            return FocusRisk::Possible;
        }
        if let PreparedPoint::Element(resolved, true) = point {
            return FocusRisk::Secure(resolved.element.clone());
        }
        let hit = match &ctx.current {
            Current::Window(_, win) => self.backend.element_at(win, x, y).and_then(|hit| {
                let Some(el) = hit else {
                    return Ok(FocusRisk::Possible);
                };
                let info = self.read_node(&el, ReadOpts::IDENTITY)?;
                Ok(if info.secure {
                    FocusRisk::Secure(el)
                } else if click_focus && matches!(info.role.as_str(), "textfield" | "textarea") {
                    FocusRisk::Explicit(el)
                } else {
                    FocusRisk::Possible
                })
            }),
            Current::Display(_) => self
                .backend
                .secure_screen_element_at(x, y)
                .map(|hit| hit.map_or(FocusRisk::Possible, FocusRisk::Secure)),
        };
        match hit {
            Ok(risk) => risk,
            Err(e)
                if e.kind == ErrorKind::Unsupported
                    && ctx
                        .current
                        .window()
                        .is_ok_and(|(_, w)| self.backend.no_keyboard_accessibility(w)) =>
            {
                FocusRisk::Possible
            }
            _ => FocusRisk::Unverified,
        }
    }

    pub(super) fn before_focus_change(
        &self,
        ctx: &RunCtx<'_, B::Element>,
        mut risk: FocusRisk<B::Element>,
    ) -> Option<PendingFocus<B::Element>> {
        if !ctx.watch_focus {
            return None;
        }
        let previous = ctx.pending_focus.as_ref();
        let mut before = if matches!(risk, FocusRisk::Secure(_)) && previous.is_none() {
            None
        } else {
            self.keyboard_window(ctx)
                .ok()
                .flatten()
                .and_then(|w| self.backend.focused_element(&w).ok())
        };
        // One focus change can be the older action's; only a settled focus covers both.
        let chained = previous.is_some_and(|p| p.chained || !matches!(p.risk, FocusRisk::Window));
        if let Some(previous) = previous {
            match &previous.risk {
                FocusRisk::Secure(field)
                    if before.as_ref().and_then(Option::as_ref).is_some_and(|el| {
                        // The hit wrapper and its focused inner editor can be separate nodes.
                        el == field
                            || self
                                .read_node(el, ReadOpts::IDENTITY)
                                .is_ok_and(|info| info.secure)
                    }) =>
                {
                    if !matches!(risk, FocusRisk::Secure(_)) {
                        risk = FocusRisk::Unverified;
                    }
                }
                FocusRisk::Secure(field) => {
                    risk = FocusRisk::Secure(field.clone());
                    before = None;
                }
                FocusRisk::Unverified if !matches!(risk, FocusRisk::Secure(_)) => {
                    risk = FocusRisk::Unverified;
                    before = previous.before.clone();
                }
                FocusRisk::Possible if matches!(risk, FocusRisk::Unverified) => {
                    before = None;
                }
                _ => {}
            }
        }
        Some(PendingFocus {
            risk,
            before,
            chained,
        })
    }

    pub(super) fn confirm_before_target_focus(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
    ) -> Result<(), Flow> {
        let mut observed_secure = false;
        let result = self.confirm_focus_impl(ctx, &mut observed_secure);
        if observed_secure {
            // The secure field is now the baseline. Moving away from it is safe,
            // but not sending a key until the new focus has been verified.
            Ok(())
        } else {
            result
        }
    }

    pub(super) fn focus_changed(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        pending: Option<PendingFocus<B::Element>>,
    ) {
        ctx.pending_focus = pending;
    }

    pub(super) fn focus_window_changed(&self, ctx: &mut RunCtx<'_, B::Element>) {
        ctx.pending_focus = ctx.watch_focus.then_some(PendingFocus {
            risk: FocusRisk::Window,
            before: None,
            chained: false,
        });
    }

    pub(super) fn rebind_focus(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        id: u32,
        window: &WindowInfo<B::Element>,
    ) {
        if let Some(pending) = ctx.pending_focus.take() {
            if let Some(old) = ctx.current.window_id() {
                ctx.window_focus.insert(old, pending);
            } else if !matches!(pending.risk, FocusRisk::Window) {
                let same_window = self
                    .backend
                    .keyboard_window()
                    .is_ok_and(|found| found.is_some_and(|found| found.element == window.element));
                let has_saved = ctx.window_focus.remove(&id).is_some();
                // A screen hit can name an inactive window's secure field.
                // Otherwise there is no reliable baseline across different windows.
                ctx.pending_focus = Some(
                    if !has_saved && (same_window || matches!(pending.risk, FocusRisk::Secure(_))) {
                        pending
                    } else {
                        PendingFocus {
                            risk: FocusRisk::Unverified,
                            before: None,
                            chained: pending.chained || has_saved,
                        }
                    },
                );
                return;
            }
        }
        if let Some(pending) = ctx.window_focus.remove(&id) {
            ctx.pending_focus = Some(pending);
        } else {
            self.focus_window_changed(ctx);
        }
    }

    pub(super) fn pointer_focus_changed(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        pending: Option<PendingFocus<B::Element>>,
        result: &Result<(), Flow>,
        single_plain_click: bool,
    ) {
        if !matches!(result, Err(Flow::Fail(f)) if f.delivery == InputDelivery::NotSent
            || (single_plain_click && matches!(f.reason, "occluded" | "offscreen" | "secure_input" | "secure_field")))
        {
            self.focus_changed(ctx, pending);
        }
    }

    pub(super) fn check_pointer_keys(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        risk: &FocusRisk<B::Element>,
    ) -> Result<(), Flow> {
        if !matches!(risk, FocusRisk::Possible | FocusRisk::Explicit(_)) {
            return Err(secure_focus());
        }
        self.confirm_focus(ctx)?;
        let window = self
            .keyboard_window(ctx)
            .ok()
            .flatten()
            .ok_or_else(secure_focus)?;
        match self.backend.focused_element(&window) {
            Ok(Some(el))
                if self
                    .read_node(&el, ReadOpts::IDENTITY)
                    .is_ok_and(|info| !info.secure) =>
            {
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(e)
                if e.kind == ErrorKind::Unsupported
                    && self.backend.no_keyboard_accessibility(&window) =>
            {
                Ok(())
            }
            _ => Err(secure_focus()),
        }
    }

    pub(super) fn typed_editor(
        &self,
        ctx: &RunCtx<'_, B::Element>,
    ) -> Option<TypedEditor<B::Element>> {
        let window = self.keyboard_window(ctx).ok()??;
        let element = self.backend.focused_element(&window).ok()??;
        let info = self.read_node(&element, ReadOpts::IDENTITY).ok()?;
        if info.secure || info.role != "textarea" {
            return None;
        }
        let expected = self.backend.focused_text_length(&element).ok()??;
        let unit = self.backend.text_unit(&element);
        Some(TypedEditor {
            element,
            expected,
            unit,
        })
    }

    pub(super) fn wait_for_typed_length(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        editor: &TypedEditor<B::Element>,
    ) -> Result<bool, Flow> {
        let deadline = Instant::now() + TEXT_LENGTH_DEADLINE;
        loop {
            self.check_stop(ctx)?;
            let Ok(Some(length)) = self.backend.focused_text_length(&editor.element) else {
                return Ok(false);
            };
            if length == editor.expected {
                self.check_stop(ctx)?;
                return Ok(true);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if length > editor.expected || left.is_zero() {
                return Ok(false);
            }
            self.sleep_checked(ctx, left.min(Duration::from_millis(2)))?;
        }
    }

    pub(super) fn confirm_focus(&self, ctx: &mut RunCtx<'_, B::Element>) -> Result<(), Flow> {
        self.confirm_focus_impl(ctx, &mut false)
    }

    fn confirm_focus_impl(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        observed_secure: &mut bool,
    ) -> Result<(), Flow> {
        if ctx.pending_focus.is_none() {
            return Ok(());
        }
        let mut deadline = Instant::now() + FOCUS_DEADLINE;
        let limit = Instant::now() + FOCUS_LIMIT;
        let mut checked_tree = false;
        let mut may_be_stable = true;
        let mut query_failed = false;
        let mut first_sample = true;
        let mut last_nonsecure = None;
        loop {
            self.check_stop(ctx)?;
            let started = Instant::now();
            let pending = ctx.pending_focus.as_ref().expect("pending focus");
            let stable_allowed = matches!(pending.risk, FocusRisk::Possible)
                || pending.chained
                    && matches!(pending.risk, FocusRisk::Explicit(_) | FocusRisk::Unverified);
            let scan_allowed = matches!(
                pending.risk,
                FocusRisk::Possible | FocusRisk::Explicit(_) | FocusRisk::Window
            );
            let mut secure = None;
            let mut confirmed = false;
            let mut same_nonsecure = false;
            let mut answered = false;
            if let Ok(Some(window)) = self.keyboard_window(ctx) {
                let focus = self.backend.focused_element(&window);
                let mut scan = None;
                match focus {
                    Ok(Some(el)) if matches!(&pending.risk, FocusRisk::Secure(expected) if expected == &el) => {
                        secure = Some(el)
                    }
                    Ok(Some(el)) => match self.read_node(&el, ReadOpts::IDENTITY) {
                        Ok(info) if info.secure => secure = Some(el),
                        Ok(_) => {
                            answered = true;
                            let before = pending.before.as_ref().map(Option::as_ref);
                            confirmed = match &pending.risk {
                                FocusRisk::Window => true,
                                FocusRisk::Explicit(expected) => expected == &el,
                                FocusRisk::Possible | FocusRisk::Unverified => {
                                    before.is_some_and(|before| before != Some(&el))
                                }
                                FocusRisk::Secure(_) => false,
                            };
                            let acceptable = confirmed
                                || matches!(pending.risk, FocusRisk::Possible)
                                    && (pending.chained || before == Some(Some(&el)));
                            let current = acceptable.then_some(el);
                            same_nonsecure = acceptable && last_nonsecure == current;
                            if acceptable && !same_nonsecure && !query_failed {
                                // Count the quiet period from the latest move.
                                deadline = started + FOCUS_DEADLINE;
                                same_nonsecure = deadline <= limit;
                                may_be_stable = same_nonsecure;
                            }
                            last_nonsecure = current;
                            if pending.chained {
                                confirmed = false;
                            } else if !confirmed && scan_allowed {
                                scan = Some(started + PASSWORD_SCAN_BUDGET);
                            }
                        }
                        Err(_) => {}
                    },
                    Ok(None) => {
                        // Toolkits report no focus for a moment while it moves.
                        answered = true;
                        last_nonsecure = None;
                        if scan_allowed {
                            scan = Some(started + PASSWORD_SCAN_BUDGET);
                        }
                    }
                    Err(e) if e.kind == ErrorKind::Unsupported => {
                        confirmed = scan_allowed && self.backend.no_keyboard_accessibility(&window);
                    }
                    Err(_) => {}
                }
                if let Some(scan_until) = scan.filter(|_| !checked_tree) {
                    checked_tree = true;
                    match self.no_password_fields(&window.element, scan_until) {
                        Some(no_password) => confirmed = no_password,
                        None => {
                            query_failed = true;
                            may_be_stable = false;
                        }
                    }
                }
            }
            if let Some(field) = secure {
                if pending.chained && matches!(pending.risk, FocusRisk::Unverified)
                    && pending.before.as_ref().and_then(Option::as_ref) == Some(&field)
                    && started < deadline
                {
                    self.sleep_checked(ctx, (deadline - started).min(self.cfg.poll_interval).min(Duration::from_millis(10)))?;
                    first_sample = false;
                    continue;
                }
                // A later action can prove that focus moved away from this field.
                ctx.pending_focus = Some(PendingFocus {
                    risk: FocusRisk::Unverified,
                    before: Some(Some(field)),
                    chained: pending.chained,
                });
                *observed_secure = true;
                return Err(secure_focus());
            }
            if confirmed {
                ctx.pending_focus = None;
                return Ok(());
            }
            query_failed |= !answered;
            may_be_stable &= same_nonsecure;
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                // A slow identity read cannot substitute for a new focus sample
                // started after the deadline. Later app-scheduled changes remain possible.
                if may_be_stable && stable_allowed {
                    if !first_sample && started >= deadline {
                        ctx.pending_focus = None;
                        return Ok(());
                    }
                } else {
                    if matches!(pending.risk, FocusRisk::Possible | FocusRisk::Explicit(_)) {
                        let pending = ctx.pending_focus.as_mut().expect("pending focus");
                        // A chain already needs a settled focus, so the next step may
                        // look for one again.
                        pending.risk = if pending.chained {
                            FocusRisk::Possible
                        } else {
                            FocusRisk::Unverified
                        };
                    }
                    return Err(secure_focus());
                }
            } else {
                self.sleep_checked(
                    ctx,
                    left.min(self.cfg.poll_interval)
                        .min(Duration::from_millis(10)),
                )?;
            }
            first_sample = false;
        }
    }

    // None means an accessibility query failed, not simply that the budget ran out.
    fn no_password_fields(&self, root: &B::Element, deadline: Instant) -> Option<bool> {
        let mut level = vec![root.clone()];
        let mut seen = 0;
        while !level.is_empty() {
            let mut next = Vec::new();
            for batch in level.chunks(B::BATCH.max(1)) {
                if Instant::now() >= deadline || seen + batch.len() > PASSWORD_SCAN_LIMIT {
                    return Some(false);
                }
                seen += batch.len();
                let reads = batch
                    .iter()
                    .map(|el| (el.clone(), ReadOpts::IDENTITY))
                    .collect::<Vec<_>>();
                let infos = self.backend.read_many_before(&reads, deadline);
                if infos.len() != batch.len() {
                    return None;
                }
                for info in infos {
                    if info.ok()?.secure {
                        return Some(false);
                    }
                }
                let limit = PASSWORD_SCAN_LIMIT - seen - next.len();
                let children = self.backend.children_many_before(batch, limit, deadline);
                if children.len() != batch.len() {
                    return None;
                }
                for children in children {
                    let children = children.ok()?;
                    if children.total != children.items.len()
                        || children.total > PASSWORD_SCAN_LIMIT - seen - next.len()
                    {
                        return Some(false);
                    }
                    next.extend(children.items);
                }
            }
            level = next;
        }
        Some(Instant::now() < deadline)
    }
}
