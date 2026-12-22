/* Build-time substitution of current Node and Nub versions into docs code samples.
   Replaces `{{NODE_VERSION}}`, `{{NODE_MAJOR}}`, and `{{NUB_VERSION}}` inside fenced
   code blocks and inline code. */

import { existsSync, readFileSync } from 'node:fs';
import path from 'node:path';
import { getLatestNode, type NodeVersion } from './node-version.ts';

function readNubVersion(): string {
  const candidates = [
    path.resolve(process.cwd(), '../npm/nub/package.json'),
    path.resolve(process.cwd(), 'npm/nub/package.json'),
    path.resolve(import.meta.dirname, '../../npm/nub/package.json'),
    path.resolve(import.meta.dirname, '../../../npm/nub/package.json'),
  ];
  for (const pkgPath of candidates) {
    if (!existsSync(pkgPath)) continue;
    try {
      const parsed = JSON.parse(readFileSync(pkgPath, 'utf8')) as { version?: string };
      if (parsed.version) return parsed.version;
    } catch {}
  }
  return '0.11.3';
}

const NUB_VERSION = readNubVersion();
let cached: Promise<NodeVersion> | undefined;
function latestNode(): Promise<NodeVersion> {
  return (cached ??= getLatestNode());
}

function applyVersionSubstitutions(value: string, full: string, major: string): string {
  return value
    .split('{{NODE_VERSION}}').join(full)
    .split('{{NODE_MAJOR}}').join(major)
    .split('{{NUB_VERSION}}').join(NUB_VERSION);
}

/** Resolve `{{NODE_VERSION}}`, `{{NODE_MAJOR}}`, and `{{NUB_VERSION}}` in raw Markdown/MDX text. */
export async function substituteVersions(source: string): Promise<string> {
  const { full, major } = await latestNode();
  return applyVersionSubstitutions(source, full, major);
}

export function remarkNodeVersion() {
  return async (tree: unknown): Promise<void> => {
    const { full, major } = await latestNode();
    const walk = (node: unknown): void => {
      if (!node || typeof node !== 'object') return;
      const n = node as { type?: string; value?: unknown; children?: unknown[] };
      if ((n.type === 'code' || n.type === 'inlineCode') && typeof n.value === 'string') {
        n.value = applyVersionSubstitutions(n.value, full, major);
      }
      if (Array.isArray(n.children)) for (const child of n.children) walk(child);
    };
    walk(tree);
  };
}
