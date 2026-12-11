#!/usr/bin/env node
// Reads and updates Darjeeling's dev-mode inline comments from `.darjeeling/`.
//
//   darjeeling-comments list [--open] [--path /blog/foo] [--json] [--dir <path>]
//   darjeeling-comments resolve <id> [--note "..."] [--status addressed|wontfix] [--dir <path>]
//   darjeeling-comments clear [--all] [--dir <path>]
//
// Two-files-two-owners: the browser/Vite server owns `.darjeeling/comments.json`; coding agents
// only write `.darjeeling/comments-agent.json`.

import { randomBytes } from 'node:crypto';
import { existsSync, mkdirSync, readFileSync, renameSync, writeFileSync } from 'node:fs';
import path from 'node:path';

const args = process.argv.slice(2);

function usage(code = 2) {
  console.error(
    [
      'usage:',
      '  darjeeling-comments list [--open] [--path /route] [--json] [--dir <path>]',
      '  darjeeling-comments resolve <id> [--note "..."] [--status addressed|wontfix] [--dir <path>]',
      '  darjeeling-comments clear [--all] [--dir <path>]',
    ].join('\n'),
  );
  process.exit(code);
}

const VALUE_FLAGS = new Set(['--dir', '--path', '--note', '--status']);

function parseArgs(argv) {
  const positionals = [];
  const flags = new Map();
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === '-h' || a === '--help') usage(0);
    if (a.startsWith('--')) {
      const eq = a.indexOf('=');
      if (eq !== -1) {
        flags.set(a.slice(0, eq), a.slice(eq + 1));
      } else if (VALUE_FLAGS.has(a)) {
        const next = argv[++i];
        if (next === undefined) {
          console.error(`darjeeling-comments: ${a} requires a value`);
          process.exit(2);
        }
        flags.set(a, next);
      } else {
        flags.set(a, true);
      }
    } else {
      positionals.push(a);
    }
  }
  return { positionals, flags };
}

function resolveStoreDir(dirFlag) {
  if (!dirFlag) return path.resolve(process.cwd(), '.darjeeling');
  const abs = path.resolve(dirFlag);
  if (path.basename(abs) === '.darjeeling') return abs;
  if (existsSync(path.join(abs, 'comments.json')) || existsSync(path.join(abs, 'comments-agent.json'))) return abs;
  if (existsSync(path.join(abs, '.darjeeling')) || existsSync(path.join(abs, 'docs.config.ts')) || existsSync(path.join(abs, 'package.json'))) {
    return path.join(abs, '.darjeeling');
  }
  return abs;
}

function readJson(file, fallback) {
  try {
    return JSON.parse(readFileSync(file, 'utf8'));
  } catch {
    return fallback;
  }
}

function writeAtomic(file, value) {
  mkdirSync(path.dirname(file), { recursive: true });
  const tmp = `${file}.${process.pid}.${randomBytes(4).toString('hex')}.tmp`;
  writeFileSync(tmp, `${JSON.stringify(value, null, 2)}\n`, 'utf8');
  renameSync(tmp, file);
}

function readComments(file) {
  const raw = readJson(file, { version: 1, comments: [] });
  if (Array.isArray(raw)) return raw;
  return Array.isArray(raw?.comments) ? raw.comments : [];
}

function readAgent(file) {
  const raw = readJson(file, {});
  return raw && typeof raw === 'object' && !Array.isArray(raw) ? raw : {};
}

function normalizePathname(value) {
  const cleaned = String(value).trim();
  if (!cleaned || cleaned === '/') return '/';
  return cleaned.startsWith('/') ? cleaned.replace(/\/+$/, '') || '/' : `/${cleaned.replace(/\/+$/, '')}`;
}

function formatMarkdown(comments, agent) {
  const sorted = [...comments].sort((a, b) => {
    const fa = a.source?.file ?? '\uffff';
    const fb = b.source?.file ?? '\uffff';
    if (fa !== fb) return fa.localeCompare(fb);
    return (a.source?.startLine ?? 0) - (b.source?.startLine ?? 0);
  });

  const byFile = new Map();
  for (const c of sorted) {
    const key = c.source?.file ?? '(no source location)';
    const list = byFile.get(key) ?? [];
    list.push(c);
    byFile.set(key, list);
  }

  const sections = [];
  for (const [file, list] of byFile) {
    const lines = [`## ${file}`];
    for (const c of list) {
      const loc = c.source
        ? `${c.source.file}:${c.source.startLine}-${c.source.endLine}`
        : c.pathname;
      const res = agent[c.id];
      const tags = [];
      if (c.resolved) tags.push('resolved');
      if (res?.status) tags.push(res.status);
      const tagStr = tags.length ? ` [${tags.join(', ')}]` : '';
      const headingStr = c.headingId ? ` #${c.headingId}` : '';

      lines.push('');
      lines.push(`### ${loc} (\`${c.id}\`) — \`${c.pathname}\`${headingStr}${tagStr}`);
      const prefix = c.quote?.prefix ? `…${c.quote.prefix.trimStart()}` : '';
      const exact = c.quote?.exact ?? '';
      const suffix = c.quote?.suffix ? `${c.quote.suffix.trimEnd()}…` : '';
      lines.push(`> ${`${prefix}**${exact}**${suffix}`.replace(/\n+/g, ' ')}`);
      lines.push('');
      lines.push(c.body);
      if (res?.note) {
        lines.push('');
        lines.push(`_Agent (${res.status}): ${res.note}_`);
      }
    }
    sections.push(lines.join('\n'));
  }
  return sections.join('\n\n');
}

const { positionals, flags } = parseArgs(args);
const [command, ...rest] = positionals;
if (!command) usage(2);

const storeDir = resolveStoreDir(flags.get('--dir'));
const commentsFile = path.join(storeDir, 'comments.json');
const agentFile = path.join(storeDir, 'comments-agent.json');

if (command === 'list') {
  const onlyOpen = Boolean(flags.get('--open'));
  const pathFilter = flags.has('--path') ? normalizePathname(flags.get('--path')) : null;
  const asJson = Boolean(flags.get('--json'));

  const allComments = readComments(commentsFile);
  const allAgent = readAgent(agentFile);

  const filtered = allComments.filter((c) => {
    if (pathFilter && normalizePathname(c.pathname) !== pathFilter) return false;
    if (onlyOpen) {
      if (c.resolved) return false;
      const status = allAgent[c.id]?.status;
      if (status === 'addressed' || status === 'wontfix') return false;
    }
    return true;
  });

  if (asJson) {
    const filteredAgent = Object.fromEntries(filtered.filter((c) => allAgent[c.id]).map((c) => [c.id, allAgent[c.id]]));
    console.log(JSON.stringify({ comments: filtered, agent: filteredAgent }, null, 2));
    process.exit(0);
  }

  if (filtered.length === 0) {
    console.log(onlyOpen ? 'No open comments.' : 'No comments.');
    process.exit(0);
  }

  console.log(formatMarkdown(filtered, allAgent));
  process.exit(0);
}

if (command === 'resolve') {
  const id = rest[0];
  if (!id) {
    console.error('darjeeling-comments: resolve requires a comment <id>');
    process.exit(2);
  }
  const status = flags.get('--status') ?? 'addressed';
  if (status !== 'addressed' && status !== 'wontfix') {
    console.error(`darjeeling-comments: --status must be "addressed" or "wontfix", got ${JSON.stringify(status)}`);
    process.exit(2);
  }
  const note = flags.get('--note');
  const agent = readAgent(agentFile);
  agent[id] = {
    status,
    ...(typeof note === 'string' && note.trim() ? { note: note.trim() } : {}),
    at: new Date().toISOString(),
  };
  writeAtomic(agentFile, agent);
  console.log(`Resolved ${id} (${status})`);
  process.exit(0);
}

if (command === 'clear') {
  const clearAll = Boolean(flags.get('--all'));
  const agent = readAgent(agentFile);
  const comments = readComments(commentsFile);
  const commentsById = new Map(comments.map((c) => [c.id, c]));

  let removed = 0;
  const next = {};
  for (const [id, entry] of Object.entries(agent)) {
    const comment = commentsById.get(id);
    if (clearAll || !comment || comment.resolved) {
      removed++;
    } else {
      next[id] = entry;
    }
  }
  if (removed > 0 || existsSync(agentFile)) {
    writeAtomic(agentFile, next);
  }
  console.log(`Cleared ${removed} ${removed === 1 ? 'entry' : 'entries'} from ${path.relative(process.cwd(), agentFile) || agentFile}`);
  process.exit(0);
}

console.error(`darjeeling-comments: unknown command ${JSON.stringify(command)}`);
usage(2);
