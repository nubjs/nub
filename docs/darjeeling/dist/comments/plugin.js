// Dev-only Vite plugin for inline prose comments: serves `/__darjeeling/comments` under strict
// localhost security, persists user comments in `.darjeeling/comments.json`, and polls
// `.darjeeling/comments-agent.json` for agent resolutions to push live over Vite's WebSocket.
// `apply: 'serve'` ensures it is completely absent from `vite build` and `vite preview`.
import { randomBytes } from 'node:crypto';
import { mkdir, readFile, rename, stat, writeFile } from 'node:fs/promises';
import path from 'node:path';
import { stripBase } from "../router/match.js";
const ENDPOINT = '/__darjeeling/comments';
const MAX_BODY = 1_048_576; // 1 MB
const POLL_MS = 500;
const LOOPBACK = new Set(['127.0.0.1', '::1', '::ffff:127.0.0.1']);
async function readJson(file, fallback) {
    try {
        return JSON.parse(await readFile(file, 'utf8'));
    }
    catch {
        return fallback;
    }
}
async function writeAtomic(file, data) {
    await mkdir(path.dirname(file), { recursive: true });
    const tmp = `${file}.${process.pid}.${randomBytes(4).toString('hex')}.tmp`;
    await writeFile(tmp, `${JSON.stringify(data, null, 2)}\n`, 'utf8');
    await rename(tmp, file);
}
async function fileSig(file) {
    try {
        const info = await stat(file);
        return `${info.mtimeMs}:${info.size}`;
    }
    catch {
        return '0:0';
    }
}
function readBody(req, limit) {
    return new Promise((resolve, reject) => {
        let size = 0;
        const chunks = [];
        req.on('data', (chunk) => {
            size += chunk.length;
            if (size > limit) {
                reject(Object.assign(new Error('Request body too large'), { status: 413 }));
                req.destroy();
            }
            else {
                chunks.push(chunk);
            }
        });
        req.on('end', () => resolve(Buffer.concat(chunks)));
        req.on('error', reject);
    });
}
function sendJson(res, status, value) {
    res.statusCode = status;
    res.setHeader('Content-Type', 'application/json; charset=utf-8');
    res.setHeader('Cache-Control', 'no-store');
    res.end(JSON.stringify(value));
}
function allowedHostsFor(server, config) {
    const addr = server.httpServer?.address();
    const port = typeof addr === 'object' && addr ? addr.port : (config.server.port ?? 5173);
    const hosts = new Set([`localhost:${port}`, `127.0.0.1:${port}`, `[::1]:${port}`]);
    if (port === 80) {
        hosts.add('localhost');
        hosts.add('127.0.0.1');
        hosts.add('[::1]');
    }
    return hosts;
}
function normalizePathname(value) {
    const cleaned = value.trim();
    if (!cleaned || cleaned === '/')
        return '/';
    return cleaned.startsWith('/') ? cleaned.replace(/\/+$/, '') || '/' : `/${cleaned.replace(/\/+$/, '')}`;
}
function parseQuote(value) {
    if (!value || typeof value !== 'object')
        return null;
    const q = value;
    if (typeof q.exact !== 'string' || !q.exact.trim())
        return null;
    return {
        exact: q.exact,
        prefix: typeof q.prefix === 'string' ? q.prefix : '',
        suffix: typeof q.suffix === 'string' ? q.suffix : '',
    };
}
function parseSource(value) {
    if (!value || typeof value !== 'object')
        return undefined;
    const s = value;
    if (typeof s.file !== 'string' || !s.file.trim())
        return undefined;
    if (typeof s.startLine !== 'number' || !Number.isInteger(s.startLine) || s.startLine < 1)
        return undefined;
    if (typeof s.endLine !== 'number' || !Number.isInteger(s.endLine) || s.endLine < s.startLine)
        return undefined;
    return { file: s.file.trim(), startLine: s.startLine, endLine: s.endLine };
}
function matchRoute(rawUrl, base) {
    const pathname = new URL(rawUrl, 'http://localhost').pathname;
    const candidates = [pathname];
    const stripped = stripBase(pathname, base);
    if (stripped && stripped !== pathname)
        candidates.push(stripped);
    for (const candidate of candidates) {
        if (candidate === ENDPOINT || candidate === `${ENDPOINT}/`)
            return { matched: true };
        if (candidate.startsWith(`${ENDPOINT}/`)) {
            const rest = candidate.slice(ENDPOINT.length + 1);
            if (rest && !rest.includes('/'))
                return { matched: true, id: decodeURIComponent(rest) };
        }
    }
    return { matched: false };
}
/** Vite dev plugin serving `/__darjeeling/comments` and syncing `.darjeeling/comments-agent.json`. */
export function commentsPlugin() {
    let config;
    let root = process.cwd();
    return {
        name: 'darjeeling:comments',
        apply: 'serve',
        config(user) {
            const prev = user.server?.watch?.ignored;
            const list = Array.isArray(prev) ? prev : prev ? [prev] : [];
            return {
                server: {
                    watch: {
                        ignored: [...list, '**/.darjeeling/**'],
                    },
                },
            };
        },
        configResolved(resolved) {
            config = resolved;
            root = resolved.root;
        },
        configureServer(server) {
            const storeDir = path.join(root, '.darjeeling');
            const commentsFile = path.join(storeDir, 'comments.json');
            const agentFile = path.join(storeDir, 'comments-agent.json');
            const readComments = async () => {
                const raw = await readJson(commentsFile, { version: 1, comments: [] });
                if (Array.isArray(raw))
                    return raw;
                if (raw && typeof raw === 'object' && Array.isArray(raw.comments)) {
                    return raw.comments;
                }
                return [];
            };
            const readAgent = async () => {
                const raw = await readJson(agentFile, {});
                return raw && typeof raw === 'object' && !Array.isArray(raw) ? raw : {};
            };
            const snapshot = async () => {
                const [comments, agent] = await Promise.all([readComments(), readAgent()]);
                return { comments, agent };
            };
            // Serialize mutations to `.darjeeling/comments.json` so concurrent writes never race.
            let writeQueue = Promise.resolve();
            const mutate = (fn) => {
                const next = writeQueue.then(fn, fn);
                writeQueue = next.then(() => undefined, () => undefined);
                return next;
            };
            const broadcast = async () => {
                const payload = await snapshot();
                server.ws.send('darjeeling:comments-update', payload);
            };
            // Poll `.darjeeling/comments-agent.json` mtime/size every 500ms while any WS client is connected.
            // Polling avoids macOS `fs.watch` blind spots under `~/Documents`.
            let lastAgentSig = null;
            const poll = setInterval(async () => {
                if (server.ws.clients.size === 0)
                    return;
                const sig = await fileSig(agentFile);
                if (lastAgentSig === null) {
                    lastAgentSig = sig;
                    return;
                }
                if (sig !== lastAgentSig) {
                    lastAgentSig = sig;
                    await broadcast().catch(() => { });
                }
            }, POLL_MS);
            poll.unref();
            server.httpServer?.once('close', () => clearInterval(poll));
            server.middlewares.use(async (req, res, next) => {
                const url = req.originalUrl ?? req.url ?? '/';
                const route = matchRoute(url, config.base);
                if (!route.matched)
                    return next();
                try {
                    const remote = req.socket.remoteAddress ?? '';
                    if (!LOOPBACK.has(remote))
                        return sendJson(res, 403, { error: 'loopback only' });
                    const hosts = allowedHostsFor(server, config);
                    const host = (req.headers.host ?? '').toLowerCase();
                    if (!hosts.has(host))
                        return sendJson(res, 403, { error: 'host not allowed' });
                    const method = (req.method ?? 'GET').toUpperCase();
                    const isWrite = method === 'POST' || method === 'PATCH' || method === 'DELETE';
                    if (isWrite) {
                        const origin = (req.headers.origin ?? '').toLowerCase();
                        const allowedOrigins = new Set([...hosts].map((h) => `http://${h}`));
                        if (!origin || !allowedOrigins.has(origin))
                            return sendJson(res, 403, { error: 'origin not allowed' });
                        const contentType = (req.headers['content-type'] ?? '').toLowerCase();
                        if (!contentType.startsWith('application/json'))
                            return sendJson(res, 415, { error: 'application/json required' });
                    }
                    if (method === 'GET' && !route.id) {
                        return sendJson(res, 200, await snapshot());
                    }
                    if (method === 'POST' && !route.id) {
                        const raw = (await readBody(req, MAX_BODY)).toString('utf8');
                        let parsed;
                        try {
                            parsed = JSON.parse(raw);
                        }
                        catch {
                            return sendJson(res, 400, { error: 'invalid json' });
                        }
                        const body = typeof parsed.body === 'string' ? parsed.body.trim() : '';
                        const pathname = typeof parsed.pathname === 'string' ? normalizePathname(parsed.pathname) : '';
                        const quote = parseQuote(parsed.quote);
                        if (!body || !pathname || !quote)
                            return sendJson(res, 400, { error: 'pathname, body, and quote.exact are required' });
                        const headingId = typeof parsed.headingId === 'string' && parsed.headingId.trim() ? parsed.headingId.trim() : undefined;
                        const source = parseSource(parsed.source);
                        const created = await mutate(async () => {
                            const comments = await readComments();
                            let id = `c_${randomBytes(4).toString('hex')}`;
                            while (comments.some((c) => c.id === id))
                                id = `c_${randomBytes(4).toString('hex')}`;
                            const now = new Date().toISOString();
                            const comment = {
                                id,
                                pathname,
                                body,
                                quote,
                                ...(headingId ? { headingId } : {}),
                                ...(source ? { source } : {}),
                                resolved: false,
                                createdAt: now,
                                updatedAt: now,
                            };
                            comments.push(comment);
                            await writeAtomic(commentsFile, { version: 1, comments });
                            return comment;
                        });
                        void broadcast().catch(() => { });
                        return sendJson(res, 201, { comment: created });
                    }
                    if (method === 'PATCH' && route.id) {
                        const raw = (await readBody(req, MAX_BODY)).toString('utf8');
                        let parsed;
                        try {
                            parsed = JSON.parse(raw);
                        }
                        catch {
                            return sendJson(res, 400, { error: 'invalid json' });
                        }
                        const updated = await mutate(async () => {
                            const comments = await readComments();
                            const target = comments.find((c) => c.id === route.id);
                            if (!target)
                                return null;
                            if (typeof parsed.body === 'string') {
                                const nextBody = parsed.body.trim();
                                if (!nextBody)
                                    throw Object.assign(new Error('comment body cannot be empty'), { status: 400 });
                                target.body = nextBody;
                            }
                            if (typeof parsed.resolved === 'boolean')
                                target.resolved = parsed.resolved;
                            target.updatedAt = new Date().toISOString();
                            await writeAtomic(commentsFile, { version: 1, comments });
                            return target;
                        });
                        if (!updated)
                            return sendJson(res, 404, { error: 'comment not found' });
                        void broadcast().catch(() => { });
                        return sendJson(res, 200, { comment: updated });
                    }
                    if (method === 'DELETE' && route.id) {
                        // Drain any optional body within the 1 MB cap.
                        await readBody(req, MAX_BODY);
                        const removed = await mutate(async () => {
                            const comments = await readComments();
                            const index = comments.findIndex((c) => c.id === route.id);
                            if (index === -1)
                                return false;
                            comments.splice(index, 1);
                            await writeAtomic(commentsFile, { version: 1, comments });
                            return true;
                        });
                        if (!removed)
                            return sendJson(res, 404, { error: 'comment not found' });
                        void broadcast().catch(() => { });
                        return sendJson(res, 200, { ok: true, id: route.id });
                    }
                    return sendJson(res, 405, { error: 'method not allowed' });
                }
                catch (error) {
                    const status = typeof error?.status === 'number' ? error.status : 500;
                    return sendJson(res, status, { error: error instanceof Error ? error.message : String(error) });
                }
            });
        },
    };
}
