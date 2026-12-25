//! Clipboard snapshot, keyboard route preflight, and late-read-safe cleanup.

use super::*;
use crate::backend::PasteClipboard;
use crate::engine::plan::PasteFormat;

const UNCERTAIN: &str = "Paste may have been sent, but the outcome could not be confirmed. Do not send it again.";

impl<B: Backend> Engine<B> {
    pub(super) fn paste_step(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        step: &Step,
        content: &str,
        format: PasteFormat,
    ) -> Result<(), Flow> {
        if matches!(ctx.current, Current::Display(_))
            || (step.delivery.takeover && !step.delivery.background)
        {
            self.check_takeover_allowed()?;
        }
        let rendered;
        let (text, html) = match format {
            PasteFormat::Text => (Some(content), None),
            PasteFormat::Html => (None, Some(content)),
            PasteFormat::Markdown => {
                let mut html = String::new();
                pulldown_cmark::html::push_html(&mut html, pulldown_cmark::Parser::new(content));
                rendered = html;
                (None, Some(rendered.as_str()))
            }
        };
        let delivery = self.effective_delivery(ctx, step.delivery);
        let mut may_have_sent = false;
        self.deliver(ctx, delivery, step.target.is_none(), |ctx, route| {
            // Resolve after any takeover idle wait, including on a fallback route.
            let input = self.prepare_input(ctx, step).map_err(Flow::not_sent)?;
            if matches!(input, PreparedInput::Focus(_, true)) {
                return Err(unsent("secure_field", "paste cannot write to a password field"));
            }
            let before = step.menu.as_ref().map(|_| self.open_menus(ctx))
                .transpose().map_err(Flow::not_sent)?;
            self.check_stop(ctx)?;
            let clipboard = self.backend.prepare_paste(text, html)
                .map_err(|e| backend_flow(e, "saving paste clipboard").not_sent())?;
            self.check_stop(ctx)?;
            self.begin_session(ctx, route).map_err(Flow::not_sent)?;
            self.paste_key(ctx, route, &input, clipboard, &mut may_have_sent)?;
            if let Some((path, before)) = step.menu.as_ref().zip(before) {
                self.finish_menu(ctx, path, &before, Some(route), Delivery::default())
                    .map_err(Flow::maybe_sent)?;
            }
            Ok(())
        }).map_err(|flow| if may_have_sent { flow.maybe_sent() } else { flow.not_sent() })
    }

    fn paste_key(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        route: Route,
        input: &PreparedInput<'_, B::Element>,
        clipboard: Box<dyn PasteClipboard>,
        may_have_sent: &mut bool,
    ) -> Result<(), Flow> {
        let combo = KeyCombo::parse(if cfg!(target_os = "macos") { "cmd+v" } else { "ctrl+v" })
            .expect("standard paste shortcut");
        let mut clipboard = Some(clipboard);
        let mut session = std::mem::replace(ctx.input_slot(route), SessionSlot::NotStarted);
        let mut declined = None;
        let mut pending = None;
        let result = session.active().key_transaction(&combo, Duration::ZERO, &mut |send| {
            let mut prepare = || -> Result<_, Flow> {
                let direct = self.bind_background_recipient(ctx, input, route)?;
                let recipient = self.focus_for_input(ctx, input, direct)?;
                self.confirm_recipient(ctx, &recipient)?;
                let pid = match &ctx.current {
                    Current::Window(_, win) => win.app.pid,
                    Current::Display(_) => self.backend.keyboard_window()
                        .map_err(|e| backend_flow(e, "identifying paste recipient"))?
                        .ok_or_else(|| unsent("focus_lost", "cannot identify the paste recipient"))?
                        .app.pid,
                };
                self.check_stop(ctx)?;
                Ok((recipient, pid))
            };
            let (recipient, pid) = prepare()
                .map_err(|flow| record_input_decline(&mut declined, flow.not_sent()))?;
            let mut clip = clipboard.take().expect("one paste keyboard transaction");
            clip.install(pid).map_err(|e| record_input_decline(
                &mut declined, backend_flow(e, "installing paste clipboard").not_sent(),
            ))?;
            let ready = (|| {
                self.check_stop(ctx)?;
                clip.arm().map_err(|e| backend_flow(e, "arming paste clipboard"))?;
                self.confirm_recipient(ctx, &recipient)?;
                self.check_stop(ctx)
            })();
            if let Err(flow) = ready {
                if let Err(e) = clip.finish(false, &mut || false) {
                    ctx.warn(&format!("Could not restore the paste clipboard: {}", e.message));
                }
                return Err(record_input_decline(&mut declined, flow.not_sent()));
            }
            if matches!(recipient, KeyboardRecipient::Focused) {
                pending = self.before_focus_change(ctx, FocusRisk::Possible);
            }
            let mut reason = None;
            let result = send(&mut || {
                reason = reason.or_else(|| poll_stop(ctx.cancel, ctx.guard.as_mut()));
                reason.is_some()
            });
            let attempted = !matches!(&result, Err(e) if e.kind == TakeoverErrorKind::BackgroundUnavailable);
            *may_have_sent = attempted;
            let status = clip.finish(attempted, &mut || {
                reason = reason.or_else(|| poll_stop(ctx.cancel, ctx.guard.as_mut()));
                reason.is_some()
            });
            if let Some(reason) = reason.or_else(|| poll_stop(ctx.cancel, ctx.guard.as_mut())) {
                if attempted {
                    ctx.warn(UNCERTAIN);
                }
                return Err(record_input_decline(&mut declined, Flow::Stop(reason)));
            }
            match status {
                Ok(status) if attempted && !status.requested => {
                    return Err(record_input_decline(&mut declined, fail("paste_uncertain", UNCERTAIN).maybe_sent()));
                }
                Ok(status) if !status.restored => {
                    ctx.warn("Clipboard changed during paste; the newer selection was left alone.");
                }
                Ok(_) => {}
                Err(e) => {
                    let flow = if attempted && e.kind == ErrorKind::Busy {
                        fail("paste_uncertain", UNCERTAIN).maybe_sent()
                    } else if attempted {
                        fail("paste_uncertain", format!("{UNCERTAIN} Clipboard cleanup: {}", e.message)).maybe_sent()
                    } else {
                        backend_flow(e, "restoring paste clipboard").not_sent()
                    };
                    return Err(record_input_decline(&mut declined, flow));
                }
            }
            result
        });
        *ctx.input_slot(route) = session;
        let result = if *may_have_sent && declined.is_none() && result.is_err() {
            Err(fail("paste_uncertain", UNCERTAIN).maybe_sent())
        } else {
            keyboard_result(ctx, result, declined)
        };
        self.pointer_focus_changed(ctx, pending, &result, false);
        result
    }
}
