//! Execution for callers who explicitly declare their items independent.

use std::sync::Mutex;

use super::*;

const MAX_WORKERS: usize = 12;

struct SharedGuard {
    guard: Box<dyn InputGuard>,
    interruption: Option<Interruption>,
}

struct WorkerGuard(Arc<Mutex<SharedGuard>>);

impl InputGuard for WorkerGuard {
    fn poll(&mut self) -> Option<Interruption> {
        let mut shared = self.0.lock().unwrap();
        if shared.interruption.is_none() {
            shared.interruption = shared.guard.poll();
        }
        shared.interruption
    }

    fn warnings(&self) -> Vec<String> {
        Vec::new()
    }
}

impl<B: Backend> Engine<B> {
    pub(super) fn run_unordered(
        &self,
        args: &RunArgs,
        mut parent: RunCtx<'_, B::Element>,
        report: &mut RunReport,
    ) {
        let needs_candidates = args.items.iter().any(|item| {
            let query = |target: &Target| {
                matches!(
                    target,
                    Target::Query {
                        nth: None,
                        value: None,
                        ..
                    }
                )
            };
            item.steps
                .iter()
                .filter_map(|step| step.target.as_ref())
                .any(query)
                || matches!(&item.expect, Some(Expect::Element { target, .. }) if query(target))
        });
        // Workers share candidates, never live action authorization or a
        // mutable event cursor. A verification miss still walks afresh.
        if needs_candidates {
            let (id, window) = parent.current.window().expect("unordered needs a window");
            if let Ok(collected) = self.collect_tree(
                &window.element,
                usize::MAX,
                self.cfg.snapshot_max_nodes,
                ReadOpts::IDENTITY,
                &|| parent.cancel.is_cancelled(),
            ) {
                if collected.reliable && !collected.tree.stopped && !collected.tree.truncated {
                    self.intern_tree(id, &collected.tree);
                    parent.live = Some(Arc::new(collected.tree));
                }
            }
        }
        let guard = Arc::new(Mutex::new(SharedGuard {
            guard: parent.guard,
            interruption: None,
        }));
        let next = Mutex::new(0);
        let total = args.items.len();
        let context = || RunCtx {
            current: parent.current.clone(),
            tracked: None,
            live: parent.live.clone(),
            read_live: false,
            last_input: None,
            show_cursor: parent.show_cursor,
            cancel: parent.cancel,
            guard: Box::new(WorkerGuard(guard.clone())),
            reads_only: parent.reads_only,
            settle: parent.settle,
            step: None,
            takeover: SessionSlot::NotStarted,
            background: SessionSlot::NotStarted,
            pending_focus: None,
            window_focus: BTreeMap::new(),
            watch_focus: false,
            used_fallback: false,
            reads: BTreeMap::new(),
            flow: PlanFlow::default(),
            warnings: Vec::new(),
            screenshots: Vec::new(),
            idle: IdleWait::default(),
            lease: None,
            shared_lease: false,
            recover_input: false,
            lost_lease: false,
        };
        let worker = || {
            let mut completed = Vec::new();
            loop {
                let i = {
                    let mut next = next.lock().unwrap();
                    if *next == total {
                        break;
                    }
                    let i = *next;
                    *next += 1;
                    i
                };
                let item = &args.items[i];
                let mut ctx = context();
                let result = self
                    .check_stop(&mut ctx)
                    .and_then(|()| self.run_item(&mut ctx, item));
                if matches!(result, Err(Flow::Stop(_)))
                    || (args.stop_on_mismatch && result.is_err())
                {
                    *next.lock().unwrap() = total;
                }
                completed.push((i, ctx.step, result, ctx.warnings));
            }
            completed
        };
        let mut outcomes = thread::scope(|scope| {
            let workers: Vec<_> = (1..args.items.len().min(MAX_WORKERS))
                .map(|_| scope.spawn(worker))
                .collect();
            let mut outcomes = worker();
            for w in workers {
                outcomes.extend(w.join().expect("accessibility plan worker panicked"));
            }
            outcomes
        });
        outcomes.sort_unstable_by_key(|(i, _, _, _)| *i);
        for (i, step, result, warnings) in outcomes {
            record_item(report, &args.items[i], step, result);
            for warning in warnings {
                if !parent.warnings.contains(&warning) {
                    parent.warnings.push(warning);
                }
            }
        }
        report.warnings = parent.warnings;
    }
}
