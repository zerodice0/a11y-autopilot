// Read JSON requests from stdin and execute real OMP Eval cells without prompting a model.
import { createInterface } from 'node:readline';
import { dirname, join } from 'node:path';
const sdkEntry = Bun.resolveSync('@oh-my-pi/pi-coding-agent', process.env.COMPARE_SDK);
const { AuthStorage, createAgentSession, Settings, SessionManager } = await import(sdkEntry);
const { closeDaemonClient, probeDaemon } = await import(join(dirname(sdkEntry), 'daemon/client.ts'));

async function shutdownDaemon() {
    await closeDaemonClient();
    const daemon = await probeDaemon();
    if (daemon) {
        try { await daemon.request({ op: 'shutdown' }); }
        finally { daemon.close(); }
    }
}
if (process.argv.includes('--shutdown-daemon')) {
    await shutdownDaemon();
    process.exit(0);
}
console.error('COMPARE startup: SDK loaded');

async function action({ desktop, wait }, spec) {
    const phases = {};
    async function phase(name, fn) {
        const started = performance.now();
        try { return await fn(); }
        finally { phases[name] = (phases[name] ?? 0) + performance.now() - started; }
    }
    function shotInfo(s) { return { path: s.path, width: s.width, height: s.height }; }
    function runProbe(args) {
        const proc = Bun.spawnSync([...spec.probe, ...args], { stdout: 'pipe', stderr: 'pipe' });
        if (proc.exitCode !== 0) throw Error(proc.stderr.toString().trim() || `fixture probe exited ${proc.exitCode}`);
        return JSON.parse(proc.stdout.toString());
    }
    async function heldCapture(win, handle) {
        const shot = await phase('held_capture', () => win.refreshGesture(handle, { silent: true }));
        const { inputEvents: events } = await Bun.file(spec.fixtureState).json();
        const held = events?.some(e => e.kind === 'drag') &&
            events.filter(e => e.kind === 'press').length === 1 && !events.some(e => e.kind === 'release');
        return { size: [shot.width, shot.height], held };
    }
    async function acquire(reason) {
        const grant = await phase('control', () => desktop.control.acquire({ reason }));
        if (!grant.active) throw Error(`Foreground control not granted: ${grant.reason}`);
    }
    let coordinateCapture;
    try {
        const name = spec.name;
        if (name === 'capabilities') return { value: desktop.capabilities(), phases };
        if (name === 'focused' || name === 'element_at') {
            const hit = await phase('lookup', () => name === 'focused' ? desktop.focusedElement()
                : desktop.elementAt(...spec.elementPoint));
            return { value: hit, phases };
        }
        const displayChord = name === 'chord_hold' && spec.platform === 'kwin';
        if (name === 'display_all' || name.startsWith('display_') || displayChord) {
            const selector = name === 'display_all' || spec.display === 'all' ? 'all'
                : spec.platform === 'mac' ? spec.display : 'active';
            const display = await phase('display', () => desktop.display(selector));
            const shot = await phase('capture', () => display.screenshot({ silent: true }));
            if (name === 'display_all') return { value: shotInfo(shot), phases };
            coordinateCapture = shot.path;
            if (displayChord) {
                await phase('key_hold', () => display.holdKeys(['f6', 'f7'], { duration: 0.1 }));
                return { value: true, phases };
            }
            if (name === 'display_type') {
                // Display keyboard dispatch requires a frame that pins the focused monitor.
                await phase('type', () => display.type(spec.text));
                return { value: true, phases };
            }
            const probe = ['--marker-png', shot.path];
            if (spec.displayMarker) probe.push(JSON.stringify(spec.displayMarker));
            const [x, y, w, h] = await phase('marker', () => runProbe(probe));
            const p = (fx, fy) => [Math.round(x + fx * w), Math.round(y + fy * h)];
            if (name === 'display_click')
                await phase('click', () => display.click(...p(spec.clickX, .4)));
            else
                await phase('drag', () => display.drag(spec.path.map(([fx, fy]) => p(fx, fy))));
            return { value: true, phases };
        }
        if (name === 'clipboard') {
            if (spec.text) await phase('write', () => desktop.clipboard.write(spec.text));
            const value = await phase('read', () => desktop.clipboard.read());
            return { value: new Bun.CryptoHasher('sha256').update(value ?? '').digest('hex'), phases };
        }
        if (name === 'open_app' || name === 'open_file') {
            await phase('open', () => name === 'open_app' ? desktop.apps.open(spec.app)
                : desktop.apps.open(spec.file, { app: spec.app }));
            await phase('appearance', () => desktop.window({ title: spec.title, wait: 2500 }));
            return { value: true, phases };
        }
        const win = await phase('window', () => desktop.window({ title: spec.title }));
        if (name === 'window') return { value: win.title, phases };
        if (spec.gestureStage === 'advance') {
            await phase('advance', () => win.advanceGesture(spec.handle));
            if (!spec.refresh) return { value: true, phases };
            return { value: await heldCapture(win, spec.handle), phases };
        }
        if (spec.gestureStage === 'finish') {
            try {
                await phase('finish', () => win.finishGesture(spec.handle));
            } finally {
                await desktop.control.release();
            }
            return { value: true, phases };
        }
        if (name.startsWith('tree_')) {
            const ax = await phase('tree', () => win.ax());
            const value = name === 'tree_big' ? (ax.match(/(?:Extra Item \d+|Large row \d+)/g) ?? []).length
                : ax.includes('Item 10') && ax.includes('Notes');
            return { value, phases };
        }
        async function find(title) {
            const rows = await win.find({ title });
            const el = rows.find(row => row.title === title || row.description === title);
            if (!el) throw Error(`No exact AX match for ${title}: ${JSON.stringify(rows)}`);
            return el;
        }
        const el = title => phase('lookup', () => find(title));
        const input = { takeover: spec.platform !== 'kwin' };
        let value = true;
        switch (name) {
            case 'find': value = Boolean(await el('Item 7')); break;
            case 'checks': case 'calculate': case 'branch_loop': case 'batch': {
                const ax = await phase('lookup', () => win.ax());
                const refs = new Map();
                for (const line of ax.split('\n')) {
                    const m = line.match(/-\s+[^"]+\s+"([^"\\]*)".*\[ref=(e\d+)\]/);
                    if (m) refs.set(m[1], m[2]);
                }
                // GTK exposes checked state to AT-SPI but this SDK does not expose it in Element.value().
                // The application exposes the live state as an accessible read-only field as well.
                let checked;
                if (name === 'branch_loop') {
                    const state = await el('Branch State');
                    const current = await phase('state', () => state.value());
                    if (typeof current !== 'string') throw Error('Branch State does not expose its live value');
                    checked = new Set(current.split(',').map(Number));
                }
                for (const title of spec.buttons) {
                    const ref = refs.get(title);
                    if (!ref) throw Error(`AX tree has no reference for ${title}`);
                    if (!checked?.has(Number(title.slice('Item '.length))))
                        await phase('press', () => win.ref(ref).press());
                }
                if (name === 'branch_loop') {
                    const counter = await el('Wait Result');
                    const advance = await el('Advance Counter');
                    let reached = false;
                    for (let i = 0; i < 4; ++i) {
                        await phase('press', () => advance.press());
                        const current = await phase('read', () => counter.value());
                        if (`${current}` === '4') { reached = true; break; }
                    }
                    if (!reached) throw Error('Counter did not reach 4 within four presses');
                } else if (name === 'batch') {
                    const notes = await el('Notes');
                    await phase('set_value', () => notes.setValue(spec.text));
                    const choice = await el(spec.choiceControl);
                    await phase('select', () => choice.press({ menu: [spec.choice] }));
                    const slider = await el('Fixture Slider');
                    await phase('set_value', () => slider.setValue(8));
                }
                break;
            }
            case 'text': case 'slider': {
                const target = await el(name === 'text' ? 'Notes' : 'Fixture Slider');
                await phase('set_value', () => target.setValue(name === 'text' ? spec.text : 8));
                break;
            }
            case 'korean': case 'shortcut': case 'hold': case 'chord_hold': {
                // OMP requires a fresh observation when the preceding tool's input
                // looked like activity in this window to its intervention guard.
                await phase('observe_guard', () => win.ax());
                if (name === 'korean') {
                    const target = await el('Notes');
                    await phase('type', () => target.type(spec.text, input));
                } else if (name === 'shortcut') {
                    await phase('key', () => win.press('ctrl+shift+f8', input));
                } else {
                    const keys = name === 'chord_hold' ? ['f6', 'f7'] : ['f9'];
                    await phase('key_hold', () => win.holdKeys(keys, { duration: name === 'chord_hold' ? 0.1 : 0.2, ...input }));
                }
                break;
            }
            case 'popup': {
                const target = await el(spec.choiceControl);
                await phase('select', () => target.press({ menu: [spec.choice] }));
                break;
            }
            case 'menu': await phase('menu', () => win.menu.select(spec.menu)); break;
            case 'paste_rich': {
                const editor = await el('Rich Notes');
                const shot = await phase('capture', () => win.screenshot({ silent: true }));
                coordinateCapture = shot.path;
                const purpose = 'Paste the comparison fixture’s fixed HTML payload';
                const id = shot.observationId ?? (await phase('scope', () => win.captureScoped({ purpose, silent: true }))).observationId;
                await acquire(purpose);
                try {
                    await phase('paste', () => win.paste(id, { purpose, reference: editor.ref, format: 'html', content: spec.richHtml }));
                } finally {
                    await desktop.control.release();
                }
                break;
            }
            case 'annotate': {
                const { basisId } = await phase('basis', () => win.canvasBasis());
                const { ids: [canvas] } = await phase('create', () => win.canvas(basisId, { op: 'create' }));
                let shown, moved, presentation, ids;
                const probe = async (moved, cleared) => phase('independent_probe', () =>
                    runProbe(['--annotation-probe', JSON.stringify({ ...spec, moved, cleared })]));
                try {
                    ({ ids } = await phase('add', () => win.canvas(basisId, { op: 'addMany', canvas, marks: spec.marks })));
                    presentation = await phase('show', () => win.presentCanvas(basisId, canvas, { durationMs: 5000 }));
                    shown = await probe(false, false);
                    await phase('move', async () => {
                        await win.canvas(basisId, { op: 'select', canvas, ids });
                        await win.canvas(basisId, { op: 'move', canvas, dx: 0, dy: 56 });
                    });
                    moved = await probe(true, false);
                } finally {
                    await phase('clear', () => win.canvas(basisId, { op: 'drop', canvas }));
                }
                const cleared = await probe(false, true);
                return { value: { ids, presented: presentation.presented, shown: shown.observed,
                    moved: moved.observed, cleared: cleared.observed }, phases,
                    warnings: [shown.error, moved.error, cleared.error].filter(Boolean) };
            }
            case 'wait': {
                const target = await el('Wait Result');
                value = await phase('wait', () => wait(async () => {
                    const current = await target.value();
                    if (current === 'ready') return true;
                    // GTK labels expose their rendered text as their native name, not as a Value.
                    return (await win.ax()).split('\n').some(line => line.includes('Wait Result') && line.includes('ready'));
                }, { timeout: 1500, interval: 10, label: 'Wait Result is ready' }));
                break;
            }
            default: {
                const shot = await phase('capture', () => win.screenshot({ silent: true }));
                value = shotInfo(shot);
                if (name !== 'screenshot' && name !== 'zoom') coordinateCapture = shot.path;
                if (name === 'screenshot') break;
                if (name === 'zoom') {
                    const region = { x: 25, y: 35, width: 120, height: 90 };
                    value = { full: value, zoom: shotInfo(await phase('zoom', () => win.zoom(region, { silent: true }))) };
                    break;
                }
                const [x, y, w, h] = spec.pad;
                const scaleX = (shot.coordinateWidth ?? shot.width) / win.bounds.width;
                const scaleY = (shot.coordinateHeight ?? shot.height) / win.bounds.height;
                const point = (fx, fy) => [Math.round((x + w * fx) * scaleX), Math.round((y + h * fy) * scaleY)];
                const [cx, cy] = point(spec.clickX, 0.40);
                const background = name === 'background' || name === 'background_ax' || name === 'canvas_background';
                const options = background ? { takeover: false } : name === 'canvas' ? { takeover: true } : input;
                if (background && name !== 'canvas_background' && !desktop.capabilities().backgroundWindowInput) {
                    // Do not substitute takeover when the benchmark demands background delivery.
                    throw Error('BackgroundUnavailable: desktop.capabilities().backgroundWindowInput is false');
                }
                if (name === 'canvas_background') {
                    const errors = [];
                    try { await phase('click', () => win.click(cx, cy, options)); }
                    catch (e) { errors.push(`click: ${e}`); }
                    try { await phase('drag', () => win.drag(spec.path.map(([fx, fy]) => point(fx, fy)), options)); }
                    catch (e) { errors.push(`drag: ${e}`); }
                    if (errors.length) throw Error(errors.join(' | '));
                    return { value: true, phases };
                }
                if (name === 'gesture' || name === 'gesture_calls') {
                    const purpose = 'Drag on the comparison fixture and capture while held';
                    const scoped = shot.observationId ? shot : await phase('scope', () => win.captureScoped({ purpose, silent: true }));
                    const steps = spec.path.map(([fx, fy], index) => {
                        const [x, y] = point(fx, fy);
                        return { op: index === 0 ? 'startDrag' : 'advance',
                            x: Math.round(x * scoped.coordinateWidth / (shot.coordinateWidth ?? shot.width)),
                            y: Math.round(y * scoped.coordinateHeight / (shot.coordinateHeight ?? shot.height)) };
                    });
                    await acquire(purpose);
                    let handle, retained = false;
                    try {
                        ({ handle } = await phase('start', () => win.startGesture(scoped.observationId, { purpose, steps })));
                        if (name === 'gesture_calls') {
                            retained = true;
                            return { handle, phases };
                        }
                        await phase('advance', () => win.advanceGesture(handle));
                        const middle = await heldCapture(win, handle);
                        for (let i = 2; i < steps.length; ++i)
                            await phase('advance', () => win.advanceGesture(handle));
                        return { value: middle, phases };
                    } finally {
                        if (!retained) {
                            try {
                                if (handle) await phase('finish', () => win.finishGesture(handle));
                            } finally {
                                await desktop.control.release();
                            }
                        }
                    }
                }
                await phase('pointer', async () => {
                    if (name === 'double') await win.doubleClick(cx, cy, options);
                    else if (name === 'context') {
                        await win.click(cx, cy, { button: 'right',
                            ...(spec.platform === 'mac' ? { menu: [spec.context] } : {}), ...options });
                        if (spec.platform !== 'mac') await win.press(['home', 'enter'], options);
                    }
                    else if (name === 'drag') await win.drag([point(0.3, 0.3), point(0.5, 0.5), point(0.7, 0.7)], options);
                    else if (name === 'scroll') await win.scroll(cx, cy, { dy: 240, ...options });
                    else await win.click(cx, cy, options);
                });
            }
        }
        return { value, phases };
    } catch (error) {
        return { error: String(error), phases };
    } finally {
        if (coordinateCapture) await Bun.file(coordinateCapture).delete();
    }
}

const authStorage = await AuthStorage.create(':memory:');
console.error('COMPARE startup: opening model-free SDK session');
const { session } = await createAgentSession({
    authStorage,
    cwd: process.env.COMPARE_WORK,
    agentDir: process.env.PI_CODING_AGENT_DIR,
    settings: Settings.isolated({
        'computer.enabled': true,
        'computer.takeover': process.env.COMPARE_FRONT ? 'fallback' : 'refuse',
        // These cells use only synthetic fixture content and never need the user's secret vault.
        'secrets.enabled': 'off',
    }),
    sessionManager: SessionManager.inMemory(),
    toolNames: ['eval'], enableMCP: false, enableLsp: false, disableExtensionDiscovery: true,
    noContextFiles: true, rules: [], skills: [],
    timedPromotion: false,
});
// The retained gesture uses distinct approved computer.run calls within one timed Eval cell.
async function runGestureCalls(action, spec) {
    const phases = {};
    async function run(stage, fields = {}) {
        const result = await computer.run(action, { args: [{ ...spec, gestureStage: stage, ...fields }], timeout: spec.timeout });
        for (const [key, ms] of Object.entries(result.phases))
            phases[key] = (phases[key] ?? 0) + ms;
        if (result.error) throw Error(result.error);
        return result;
    }
    try {
        const { handle } = await run('start');
        let value;
        let failure;
        try {
            ({ value } = await run('advance', { handle, refresh: true }));
            for (let i = 2; i < spec.path.length; ++i) await run('advance', { handle });
        } catch (error) {
            failure = error;
        } finally {
            try { await run('finish', { handle }); }
            catch (error) { failure ??= error; }
        }
        if (failure) throw failure;
        return { value, phases };
    } catch (error) {
        return { error: String(error), phases };
    }
}

const tool = session.agent.state.tools.find(t => t.name === 'eval');
console.error('COMPARE startup: SDK session ready');
let sequence = 0;
const reply = value => process.stdout.write(`COMPARE ${JSON.stringify(value)}\n`);
try {
    reply({ ready: true });
    for await (const line of createInterface({ input: process.stdin })) {
        const spec = JSON.parse(line);
        const request = ++sequence;
        const receipt = Bun.file(join(process.env.PI_CODING_AGENT_DIR, `receipt-${request}.json`));
        const code = `const start = performance.now();
let data;
try { data = ${spec.name === 'gesture_calls' ? `await (${runGestureCalls})(${action}, ${JSON.stringify(spec)})`
        : `await computer.run(${action}, {args: [${JSON.stringify(spec)}], timeout: ${spec.timeout}})`}; }
catch (e) { data = {error: String(e)}; }
await Bun.write(${JSON.stringify(receipt.name)}, JSON.stringify({...data, cell_ms: performance.now() - start}));`;
        const result = await tool.execute(`compare-${request}`, { language: 'js', code, timeout: spec.timeout + 1 });
        const cell = result.details?.cells?.[0];
        const output = cell?.output ?? result.content?.map(piece => piece.text).join('\n') ?? '';
        if (await receipt.exists()) {
            try {
                const data = JSON.parse(await receipt.text());
                reply({ ...data, request: spec.request, eval_ms: cell?.durationMs });
            } catch (error) {
                reply({ error: `Invalid Eval receipt: ${error}`, request: spec.request, eval_ms: cell?.durationMs });
            } finally {
                await receipt.delete();
            }
        } else reply({ error: output || 'Eval did not return its fixed receipt', request: spec.request, eval_ms: cell?.durationMs });
    }
} finally {
    try { await session.dispose(); }
    finally {
        authStorage.close();
        await shutdownDaemon();
    }
}
