// opencode_tui.js against a fake OpenCode 2 window, run by `node --test` (from assets.rs).
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

// As a module by its text: beside it here is no package.json that says `"type": "module"`.
const source = readFileSync(new URL('./opencode_tui.js', import.meta.url));
const { default: plugin } = await import(`data:text/javascript;base64,${source.toString('base64')}`);

const settle = () => new Promise((done) => setImmediate(done));

// A window whose route is `w.at`; `w.answer` is what a put does, `w.event()` is one of OpenCode's events.
function opened(at) {
  const w = { at, puts: [], answer: async () => {} };
  const entry = { put: (what) => (w.puts.push(what), w.answer()) };
  w.stop = () => {};
  w.context = {
    options: { text: 'the hint' },
    ui: { router: { current: () => w.at } },
    client: { session: { instructions: { entry } } },
    data: { listen: (tell) => ((w.event = tell), w.stop) },
  };
  w.told = () => w.puts.map((put) => put.sessionID);
  return w;
}
const session = (sessionID) => ({ type: 'session', sessionID });

test('only the session in the window is told, once, and a second one after a switch', async () => {
  const w = opened({ type: 'home' });
  assert.equal(plugin.setup(w.context), w.stop, 'OpenCode can end the listening');
  for (const at of [{ type: 'home' }, { type: 'home', sessionID: 's0' }, { type: 'session' }, undefined, null]) {
    w.at = at;
    w.event();
  }
  assert.deepEqual(w.puts, [], 'no session is shown');
  for (const id of ['s1', 's1', 's2', 's2', 's1']) {
    w.at = session(id);
    w.event();
    w.event({ type: 'session.updated', sessionID: 'another' });
    await settle();
  }
  assert.deepEqual(w.puts, ['s1', 's2'].map((sessionID) => ({ sessionID, key: 'hyper-0x', value: 'the hint' })));
});

test('a session shown from the start is told without an event, by the older interface too', () => {
  const w = opened(session('s1'));
  w.context.client = { experimental: w.context.client };
  plugin.setup(w.context);
  assert.deepEqual(w.told(), ['s1']);
});

test('a put that fails is tried again at a later event, and not after it worked', async () => {
  for (const fail of [() => Promise.reject(new Error('no')), () => { throw new Error('no'); }]) {
    const w = opened(session('s1'));
    w.answer = fail;
    plugin.setup(w.context);
    await settle();
    w.event();
    await settle();
    w.answer = async () => {};
    for (let i = 0; i < 3; i++) {
      w.event();
      await settle();
    }
    assert.deepEqual(w.told(), ['s1', 's1', 's1'], 'two failures, one success');
  }
});

test('an interface that is missing means nothing happens', async () => {
  const without = {
    options: [undefined, {}, { text: '' }],
    ui: [undefined, {}, { router: {} }, { router: { current() { throw new Error('no'); } } }],
    client: [undefined, {}, { session: {} }, { session: { instructions: {} } }, { experimental: {} },
      { session: { instructions: { entry: {} } } }],
  };
  for (const [name, values] of Object.entries(without)) {
    for (const value of values) {
      const w = opened(session('s1'));
      w.context[name] = value;
      plugin.setup(w.context);
      w.event();
      await settle();
      assert.deepEqual(w.puts, [], name);
    }
  }
  // Without events, the session shown at the start is still told.
  for (const data of [undefined, {}, { listen() { throw new Error('no'); } }]) {
    const w = opened(session('s1'));
    w.context.data = data;
    plugin.setup(w.context);
    assert.deepEqual(w.told(), ['s1']);
  }
});
