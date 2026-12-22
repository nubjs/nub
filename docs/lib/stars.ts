let cached: Promise<number | null> | undefined;

/** Fetch the repo's GitHub stargazer count once per build, with graceful null fallback offline. */
export function getStarCount(repo: string): Promise<number | null> {
  return (cached ??= fetch(`https://api.github.com/repos/${repo}`, {
    headers: { Accept: 'application/vnd.github+json' },
    signal: AbortSignal.timeout(3000),
  })
    .then(async (res) => {
      if (!res.ok) return null;
      const data = (await res.json()) as { stargazers_count?: number };
      return typeof data.stargazers_count === 'number' ? data.stargazers_count : null;
    })
    .catch(() => null));
}
