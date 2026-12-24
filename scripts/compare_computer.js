// Read JSON requests from stdin and execute real OMP Eval cells without prompting a model.
import { createInterface } from 'node:readline';
import { join } from 'node:path';
const { createAgentSession, Settings, SessionManager } =
    await import(Bun.resolveSync('@oh-my-pi/pi-coding-agent', process.env.COMPARE_SDK));

async function action({ desktop, wait }, spec) {
    const phases = {};
    async function phase(name, fn) {
        const started = performance.now();
        try { return await fn(); }
        finally { phases[name] = (phases[name] ?? 0) + performance.now() - started; }
    }
    function shotInfo(s) { return { path: s.path, width: s.width, height: s.height }; }
    let coordinateCapture;
    try {
        const name = spec.name;
        if (name === 'capabilities') return { value: desktop.capabilities(), phases };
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
        const win = await phase('window', () => desktop.window(spec.window || { title: spec.title }));
        if (name === 'window') return { value: win.title, phases, window: win.id };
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
            case 'checks': case 'calculate': {
                const ax = await phase('lookup', () => win.ax());
                const refs = new Map();
                for (const line of ax.split('\n')) {
                    const m = line.match(/-\s+[^"]+\s+"([^"\\]*)".*\[ref=(e\d+)\]/);
                    if (m) refs.set(m[1], m[2]);
                }
                for (const title of spec.buttons) {
                    const ref = refs.get(title);
                    if (!ref) throw Error(`AX tree has no reference for ${title}`);
                    await phase('press', () => win.ref(ref).press());
                }
                break;
            }
            case 'text': case 'slider': {
                const target = await el(name === 'text' ? 'Notes' : 'Fixture Slider');
                await phase('set_value', () => target.setValue(name === 'text' ? spec.text : 8));
                break;
            }
            case 'korean': case 'shortcut': case 'hold': {
                // OMP requires a fresh observation when the preceding tool's input
                // looked like activity in this window to its intervention guard.
                await phase('observe_guard', () => win.ax());
                if (name === 'korean') {
                    const target = await el('Notes');
                    await phase('type', () => target.type(spec.text, input));
                } else if (name === 'shortcut') {
                    await phase('key', () => win.press('ctrl+shift+f8', input));
                } else {
                    await phase('key_hold', () => win.holdKeys(['f9'], { duration: 0.2, ...input }));
                }
                break;
            }
            case 'popup': {
                const target = await el(spec.choiceControl);
                await phase('select', () => target.press({ menu: [spec.choice] }));
                break;
            }
            case 'menu': await phase('menu', () => win.menu.select(spec.menu)); break;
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
                const background = name === 'background' || name === 'background_ax';
                const options = background ? { takeover: false } : name === 'canvas' ? { takeover: true } : input;
                if (background && !desktop.capabilities().backgroundWindowInput) {
                    // Do not substitute takeover when the benchmark demands background delivery.
                    throw Error('BackgroundUnavailable: desktop.capabilities().backgroundWindowInput is false');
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

const { session } = await createAgentSession({
    agentDir: join(process.env.COMPARE_WORK, process.env.COMPARE_FRONT ? 'omp-front' : 'omp-strict'),
    settings: Settings.isolated({ 'computer.enabled': true, 'computer.takeover': process.env.COMPARE_FRONT ? 'fallback' : 'refuse' }),
    sessionManager: SessionManager.inMemory(),
    toolNames: ['eval'], enableMCP: false, enableLsp: false, disableExtensionDiscovery: true,
    timedPromotion: false,
});
const tool = session.agent.state.tools.find(t => t.name === 'eval');
let sequence = 0;
const reply = value => process.stdout.write(`COMPARE ${JSON.stringify(value)}\n`);
try {
    reply({ ready: true });
    for await (const line of createInterface({ input: process.stdin })) {
        const spec = JSON.parse(line);
        const code = `const start = performance.now();
let data;
try { data = await computer.run(${action}, {args: [${JSON.stringify(spec)}], timeout: ${spec.timeout}}); }
catch (e) { data = {error: String(e)}; }
print('COMPARE_RESULT ' + JSON.stringify({...data, cell_ms: performance.now() - start}));`;
        const result = await tool.execute(`compare-${++sequence}`, { language: 'js', code, timeout: spec.timeout + 1 });
        const cell = result.details?.cells?.[0];
        const output = cell?.output ?? result.content?.map(piece => piece.text).join('\n') ?? '';
        const marker = output.split('\n').find(item => item.startsWith('COMPARE_RESULT '));
        if (marker) reply({ ...JSON.parse(marker.slice('COMPARE_RESULT '.length)), eval_ms: cell?.durationMs });
        else reply({ error: output || 'Eval did not return its fixed receipt', eval_ms: cell?.durationMs });
    }
} finally {
    await session.dispose();
}
