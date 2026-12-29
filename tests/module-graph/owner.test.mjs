// What a graph's code opens belongs to the graph, and so do its uncaught errors.
import assert from 'node:assert/strict';
import { AsyncLocalStorage } from 'node:async_hooks';
import { spawnSync } from 'node:child_process';
import { once } from 'node:events';
import http from 'node:http';
import net from 'node:net';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

import { load, ModuleGraph, newGraph, project, since, sleep, until } from './harness.mjs';

/** A host server that never answers, and the sockets open to it. */
async function silentServer(t) {
  const sockets = new Set();
  const server = net.createServer((socket) => {
    sockets.add(socket);
    socket.on('error', () => {});
    socket.on('close', () => sockets.delete(socket));
    socket.resume();
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  t.after(() => {
    for (const socket of sockets) socket.destroy();
    server.close();
  });
  return { port: server.address().port, sockets };
}

const get = (port, options = {}) =>
  new Promise((resolve) => {
    http
      .get({ port, host: '127.0.0.1', agent: false, ...options }, (res) => {
        let body = '';
        res.setEncoding('utf8').on('data', (chunk) => (body += chunk)).on('end', () => resolve(body));
      })
      .on('error', (error) => resolve(error.code));
  });

/** Run the `host.mjs` of a project in a process of its own. */
const runHost = (parentURL) =>
  spawnSync(process.execPath, [fileURLToPath(new URL('host.mjs', parentURL))], { encoding: 'utf8', timeout: 15_000 });

const resources = {
  'main.mjs': `
    import { spawn } from 'node:child_process';
    import dgram from 'node:dgram';
    import fs from 'node:fs';
    import http from 'node:http';
    import net from 'node:net';
    import { Worker } from 'node:worker_threads';

    export const heard = [];
    export let ticks = 0;
    export async function start(hostPort, dir) {
      setInterval(() => { ticks++; }, 2);
      const server = http.createServer((req, res) => res.end('served'));
      server.on('close', () => heard.push('server close'));
      await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
      const socket = net.connect(hostPort, '127.0.0.1');
      for (const event of ['close', 'error', 'end']) socket.on(event, () => heard.push('socket ' + event));
      await new Promise((resolve) => socket.once('connect', resolve));
      const udp = dgram.createSocket('udp4').bind(0, '127.0.0.1');
      udp.on('close', () => heard.push('udp close'));
      const child = spawn(process.execPath, ['-e', 'setInterval(() => {}, 1000)']);
      for (const event of ['exit', 'close', 'error']) child.on(event, () => heard.push('child ' + event));
      child.stdout.on('close', () => heard.push('stdout close'));
      const worker = new Worker('setInterval(() => {}, 1000)', { eval: true });
      for (const event of ['exit', 'error']) worker.on(event, () => heard.push('worker ' + event));
      await new Promise((resolve) => worker.once('online', resolve));
      fs.watch(dir, () => heard.push('watch'));
      fetch('http://127.0.0.1:' + hostPort).then(() => heard.push('fetch'), () => heard.push('fetch rejected'));
      // Still connecting when the graph goes.
      net.connect(hostPort, '127.0.0.1').on('error', () => heard.push('connect error'));
      return { port: server.address().port, pid: child.pid };
    }`,
};

const isRunning = (pid) => {
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
};

test('dispose() closes what one graph opened, silently, and nothing else', async (t) => {
  const { port, sockets } = await silentServer(t);
  const parentURL = project(resources);
  const start = async () => {
    const graph = newGraph({ parentURL });
    const app = await graph.import('./main.mjs');
    const dir = new URL('.', parentURL);
    return { graph, app, ...(await graph.run(() => app.start(port, dir))) };
  };
  const [one, two] = await Promise.all([start(), start()]);
  await until(() => sockets.size === 6, 'both graphs have a socket, a fetch and another socket open');
  // Counted among these alone: older Nodes reconnect after an aborted fetch.
  const opened = [...sockets];
  const countOpen = () => opened.filter((socket) => !socket.destroyed).length;
  assert.deepEqual([await get(one.port), await get(two.port)], ['served', 'served']);

  one.graph.dispose();
  const { ticks } = one.app;
  const ticksOfTwo = two.app.ticks;
  await until(() => countOpen() === 3, "the disposed graph's connections close");
  await until(() => !isRunning(one.pid), 'its child process is gone');
  assert.equal(await get(one.port), 'ECONNREFUSED');
  assert.equal(await get(two.port), 'served');
  assert.equal(isRunning(two.pid), true);
  await sleep(50);
  assert.equal(one.app.ticks, ticks);
  assert.ok(two.app.ticks > ticksOfTwo);
  assert.deepEqual(one.app.heard, []);
  two.graph.dispose();
  await until(() => countOpen() === 0, 'everything is closed');
  await sleep(50);
  assert.deepEqual(two.app.heard, []);
});

test('a process whose graphs are disposed exits by itself', () => {
  const parentURL = project({
    'app.mjs': `
      import http from 'node:http'; import { Worker } from 'node:worker_threads'; import { spawn } from 'node:child_process';
      http.createServer(() => {}).listen(0); setInterval(() => {}, 1000);
      new Worker('setInterval(() => {}, 1000)', { eval: true });
      spawn(process.execPath, ['-e', 'setInterval(() => {}, 1000)'], { stdio: 'inherit' });
      process.stdin.on('data', () => {});
      console.log('from the graph');`,
    'host.mjs': `
      import { ModuleGraph } from 'node-module-graph';
      const graph = new ModuleGraph({ parentURL: import.meta.url });
      await graph.import('./app.mjs');
      await new Promise((resolve) => setTimeout(resolve, 200));
      graph.dispose();
      process.stdin.unref?.();
      console.log('from the host');`,
  });
  const { stdout, stderr, status } = runHost(parentURL);
  assert.equal(stderr, '');
  assert.deepEqual(stdout.trim().split(/\r?\n/), ['from the graph', 'from the host']);
  assert.equal(status, 0);
});

test('uncaught errors go to the graph they happened in', async (t) => {
  const { port } = await silentServer(t);
  const parentURL = project({
    'main.mjs': `
      import net from 'node:net';
      export function fail(name, port) {
        setTimeout(() => { throw new Error('timer ' + name); });
        Promise.reject(new Error('promise ' + name));
        queueMicrotask(() => { throw new Error('microtask ' + name); });
        net.connect(port, '127.0.0.1').on('connect', () => { throw new Error('socket ' + name); });
      }
      export const failOnCall = () => { throw new Error('call'); };`,
  });
  const errors = { one: [], two: [] };
  const [one, two] = ['one', 'two'].map((name) =>
    newGraph({ parentURL, onError: (error, kind) => errors[name].push(`${kind}: ${error.message}`) }),
  );
  const apps = [await one.import('./main.mjs'), await two.import('./main.mjs')];
  one.run(apps[0].fail, 'one', port);
  two.run(() => apps[1].fail('two', port));
  await until(() => errors.one.length === 4 && errors.two.length === 4, () => `every error has arrived, of ${JSON.stringify(errors)}`);
  for (const name of ['one', 'two']) {
    assert.deepEqual(errors[name].sort(), [
      `uncaughtException: microtask ${name}`,
      `uncaughtException: socket ${name}`,
      `uncaughtException: timer ${name}`,
      `unhandledRejection: promise ${name}`,
    ]);
  }
  assert.throws(() => one.run(apps[0].failOnCall), /call/);
});

test('an error that no graph takes is the process\'s', () => {
  const parentURL = project({
    'app.mjs': `setTimeout(() => { throw new Error('from the graph'); });`,
    'host.mjs': `
      import { ModuleGraph } from 'node-module-graph';
      process.on('uncaughtException', (error, origin) => console.log(origin, error.message));
      const outer = new ModuleGraph({ parentURL: import.meta.url, onError: () => { throw new Error('escaped'); } });
      await new ModuleGraph({ parentURL: import.meta.url }).import('./app.mjs');
      await outer.import('./app.mjs');`,
  });
  const { stdout } = runHost(parentURL);
  assert.deepEqual(stdout.trim().split(/\r?\n/), ['uncaughtException from the graph', 'uncaughtException escaped']);
});

test('graphs made in a graph', async () => {
  const errors = [];
  const outer = newGraph({
    parentURL: project({
      'main.mjs': `
        import { ModuleGraph } from 'node-module-graph';
        export const inner = new ModuleGraph({ parentURL: import.meta.url });
        export const app = await inner.import('./inner.mjs');
        export const current = ModuleGraph.current;`,
      'inner.mjs': `
        import { ModuleGraph } from 'node-module-graph';
        export let ticks = 0; setInterval(() => { ticks++; }, 1);
        export const { current } = ModuleGraph;
        export const fail = () => { setTimeout(() => { throw new Error('inner'); }); };`,
    }),
    onError: (error) => errors.push([error.message, ModuleGraph.current]),
  });
  const { inner, app, current } = await outer.import('./main.mjs');
  assert.equal(current, outer);
  assert.equal(app.current, inner);
  inner.run(app.fail);
  await until(() => errors.length === 1, "the inner graph's error reaches the outer one");
  assert.deepEqual(errors, [['inner', undefined]]);
  outer.dispose();
  const { ticks } = app;
  await sleep(20);
  assert.equal(app.ticks, ticks);
  assert.throws(() => inner.run(() => {}), { code: 'ERR_INVALID_STATE' });
});

test('after dispose()', async () => {
  const errors = [];
  const graph = newGraph({
    parentURL: project({
      'main.cjs': `
        let n = 0;
        exports.next = () => ++n;
        exports.require = (name) => require(name);
        exports.lazy = () => import('./lib.mjs');
        exports.leftover = async () => { await null; n = 100; setInterval(() => { n = 200; }, 1); throw new Error('late'); };
        exports.leftoverImport = async () => { await null; await import('./lib.mjs'); n = 300; };`,
      'lib.mjs': 'export const lib = 1;',
      'slow.mjs': 'await new Promise(() => {});',
    }),
    onError: (error) => errors.push(error.message),
  });
  const { default: app } = await graph.import('./main.cjs');
  assert.equal(app.next(), 1);
  const pending = graph.import('./slow.mjs');
  graph.run(app.leftover);
  graph.run(app.leftoverImport);
  graph.dispose();
  graph.dispose();
  await assert.rejects(pending, { code: 'ERR_INVALID_STATE' });
  await until(() => errors.length === 1, 'an error in what still runs is reported');
  await sleep(10);
  assert.equal(app.next(), 101);
  assert.deepEqual(errors, ['late']);
  await assert.rejects(graph.import('./main.cjs'), { code: 'ERR_INVALID_STATE' });
  await assert.rejects(app.lazy(), { code: 'ERR_INVALID_STATE' });
  assert.throws(() => app.require('./lib.mjs'), { code: 'ERR_INVALID_STATE' });
  assert.throws(() => graph.run(() => {}), { code: 'ERR_INVALID_STATE' });
});

test('[Symbol.dispose]', () => {
  const graph = new ModuleGraph();
  graph[Symbol.dispose]();
  assert.throws(() => graph.run(() => {}), { code: 'ERR_INVALID_STATE' });
});

test('run() passes arguments and returns what the function does', async () => {
  const graph = newGraph();
  assert.equal(graph.run((a, b) => a + b, 1, 2), 3);
  assert.equal(graph.run(() => ModuleGraph.current), graph);
  assert.equal(await graph.run(async () => (await sleep(1), ModuleGraph.current)), graph);
  assert.equal(ModuleGraph.current, undefined);
});

test('a function the app calls runs in the app\'s context, unless the host kept its own', async () => {
  const graph = newGraph();
  const ofHost = AsyncLocalStorage.snapshot();
  assert.deepEqual(graph.run(() => [ModuleGraph.current, ofHost(() => ModuleGraph.current)]), [graph, undefined]);
});

test('the connections a graph\'s server accepts are the graph\'s', async () => {
  const errors = [];
  const graph = newGraph({
    onError: (error) => errors.push(error.message),
    parentURL: project({
      'main.mjs': `
        import http from 'node:http';
        import net from 'node:net';
        import { ModuleGraph } from 'node-module-graph';

        export const seen = [];
        const see = (what) => seen.push([what, ModuleGraph.current]);
        const listen = (server) => new Promise((resolve) => server.listen(0, '127.0.0.1', () => resolve(server.address().port)));
        export const start = () => Promise.all([
          listen(net.createServer((socket) => {
            socket.on('close', () => see('net close'));
            socket.on('data', () => {
              see('net data');
              socket.end();
              throw new Error('thrown in data');
            });
          })),
          listen(http.createServer((req, res) => res.end('ok')).on('upgrade', (req, socket) => {
            socket.write('HTTP/1.1 101 Upgraded\\r\\nConnection: upgrade\\r\\nUpgrade: test\\r\\n\\r\\n');
            socket.on('data', () => see('upgraded data'));
          })),
        ]);`,
    }),
  });
  const app = await graph.import('./main.mjs');
  const [netPort, httpPort] = await graph.run(() => app.start());

  const socket = net.connect(netPort, '127.0.0.1').resume();
  socket.write('hello');
  await once(socket, 'close');
  const upgrade = http.get({ port: httpPort, host: '127.0.0.1', headers: { connection: 'upgrade', upgrade: 'test' } });
  const [, upgraded] = await once(upgrade, 'upgrade');
  upgraded.resume().write('hello');
  await until(() => app.seen.length === 3, 'every handler has run');
  assert.deepEqual(new Map(app.seen), new Map([['net close', graph], ['net data', graph], ['upgraded data', graph]]));
  assert.deepEqual(errors, ['thrown in data']);

  const agent = new http.Agent({ keepAlive: true });
  assert.equal(await get(httpPort, { agent }), 'ok');
  const [idle] = Object.values(agent.freeSockets).flat();
  graph.dispose();
  await Promise.all([once(idle, 'close'), once(upgraded, 'close')]);
});

test('connections that Node pools for the whole process outlive a graph', async (t) => {
  const connections = new Set();
  const server = http.createServer((req, res) => res.end('ok'));
  server.on('connection', (socket) => {
    connections.add(socket);
    socket.on('close', () => connections.delete(socket));
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  t.after(() => {
    server.close();
    server.closeAllConnections();
  });
  const url = `http://127.0.0.1:${server.address().port}`;
  const graph = newGraph({
    parentURL: project({
      'main.mjs': `
        import http from 'node:http';
        export const viaFetch = async (url) => (await fetch(url)).text();
        export const viaAgent = (url) => new Promise((resolve, reject) => {
          http.get(url, (res) => res.resume().on('end', () => resolve(res.statusCode))).on('error', reject);
        });`,
    }),
  });
  const app = await graph.import('./main.mjs');
  assert.equal(await graph.run(() => app.viaFetch(url)), 'ok');
  assert.equal(await graph.run(() => app.viaAgent(url)), 200);
  const open = connections.size;
  graph.dispose();
  await sleep(50);
  assert.equal(connections.size, open);
  assert.equal(await (await fetch(url)).text(), 'ok');
  assert.equal(await get(server.address().port, { agent: http.globalAgent }), 'ok');
});

test('fetch', async (t) => {
  const { port } = await silentServer(t);
  const url = `http://127.0.0.1:${port}`;
  const errors = [];
  const graph = newGraph({
    parentURL: project({
      'main.mjs': `
        export const settled = [];
        export const start = (url, signal) => { fetch(url, { signal }).then(() => settled.push('ok'), (e) => settled.push(e.name)); };
        export const read = async (url) => { await (await fetch(url)).text(); };`,
    }),
    onError: (error) => errors.push(error),
  });
  const app = await graph.import('./main.mjs');
  const controller = new AbortController();
  graph.run(() => app.start(url, controller.signal));
  graph.run(() => app.start(url));
  controller.abort();
  await until(() => app.settled.length === 1, "the caller's own signal works");

  const slow = http.createServer((req, res) => res.write('part'));
  slow.listen(0, '127.0.0.1');
  await once(slow, 'listening');
  t.after(() => {
    slow.close();
    slow.closeAllConnections();
  });
  graph.run(() => app.read(`http://127.0.0.1:${slow.address().port}`));
  await sleep(50);
  graph.dispose();
  await sleep(50);
  assert.deepEqual(app.settled, ['AbortError']);
  assert.deepEqual(errors, []);
});

test('the clocks that Node shares between everybody survive the graph that started them', () => {
  const parentURL = project({
    'app.mjs': `
      import http from 'node:http';
      const server = http.createServer((req, res) => res.end()).listen(0, '127.0.0.1', async () => {
        await (await fetch('http://127.0.0.1:' + server.address().port)).text();
        done();
      });
      let done; export const ready = new Promise((resolve) => { done = resolve; });`,
    'host.mjs': `
      import http from 'node:http'; import { once } from 'node:events';
      import { ModuleGraph } from 'node-module-graph';
      const graph = new ModuleGraph({ parentURL: import.meta.url });
      await (await graph.import('./app.mjs')).ready;
      graph.dispose();
      const server = http.createServer((req, res) => res.end()).listen(0, '127.0.0.1');
      await once(server, 'listening');
      const date = async () => (await fetch('http://127.0.0.1:' + server.address().port)).headers.get('date');
      const before = await date();
      await new Promise((resolve) => setTimeout(resolve, 2100));
      console.log(before === (await date()) ? 'the date is stuck' : 'the date moves');
      process.exit();`,
  });
  const { stdout, stderr } = runHost(parentURL);
  assert.equal(stdout.trim(), 'the date moves', stderr);
});

test('finished timers and sockets are let go', { skip: typeof gc !== 'function' }, async () => {
  const { spin, refs } = await load({
    'main.mjs': `
      export const refs = [];
      export const spin = async (n) => { for (let i = 0; i < n; i++) await new Promise((resolve) => refs.push(new WeakRef(setTimeout(resolve, 0)))); };`,
  });
  const graph = newGraph();
  await graph.run(() => spin(300));
  await graph.run(() => spin(1));
  gc();
  await sleep(1);
  gc();
  assert.ok(refs.filter((ref) => ref.deref() !== undefined).length < 200);
});

test('using', { skip: !since(24) }, async () => {
  const { stopped } = await import(new URL('main.mjs', project({
    'main.mjs': `import { ModuleGraph } from 'node-module-graph'; let kept; { using graph = new ModuleGraph(); kept = graph; }
      export let stopped = false; try { kept.run(() => {}); } catch { stopped = true; }`,
  })).href);
  assert.equal(stopped, true);
});
