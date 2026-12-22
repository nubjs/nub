export type NodeVersion = { full: string; major: string };

const FALLBACK: NodeVersion = { full: '26.3.0', major: '26' };

export async function getLatestNode(): Promise<NodeVersion> {
  try {
    const res = await fetch('https://nodejs.org/dist/index.json', {
      signal: AbortSignal.timeout(4000),
    });
    if (!res.ok) return FALLBACK;
    const all = (await res.json()) as { version: string }[];
    // nodejs.org lists the next major's alphas first.
    const latest = all.find(({ version }) => !version.includes('-'));
    const full = latest?.version.replace(/^v/, '');
    if (!full) return FALLBACK;
    return { full, major: full.split('.')[0]! };
  } catch {
    return FALLBACK;
  }
}
