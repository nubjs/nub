export function Bench({
  label,
  rows,
  max,
  accent = 'ember',
  source,
  caption,
  unit,
}: {
  label: string;
  rows: { cmd: string; ms: number; ratio?: number | null; label?: string; us?: boolean }[];
  max: number;
  accent?: 'ember' | 'acid' | 'sky';
  source?: string;
  caption?: string;
  unit?: string;
}) {
  return (
    <div className="not-prose my-6">
      <div className="nub-code-panel rounded-xl border p-6">
        <p className="nub-code-muted mb-5 font-mono text-[0.7rem] uppercase tracking-[0.14em]">
          {label}
        </p>
        <BenchBars accent={accent} max={max} rows={rows} unit={unit} />
      </div>
      {(caption || source) && (
        <p className="mx-auto mt-2.5 max-w-full sm:max-w-[60%] text-center text-xs text-fd-muted-foreground">
          {caption ? <span>{caption} </span> : null}
          {source ? (
            <a
              href={source}
              target="_blank"
              rel="noopener noreferrer"
              className="nub-code-link nub-code-muted underline decoration-dotted underline-offset-4"
            >
              View benchmark →
            </a>
          ) : null}
        </p>
      )}
    </div>
  );
}

export function BenchBars({
  rows,
  max,
  accent = 'ember',
  unit = 'ms',
}: {
  rows: { cmd: string; ms: number; ratio?: number | null; label?: string; us?: boolean }[];
  max: number;
  accent?: 'ember' | 'acid' | 'sky' | 'pink';
  unit?: string;
}) {
  const barAccent =
    accent === 'acid' ? 'bg-acid' : accent === 'sky' ? 'bg-sky' : accent === 'pink' ? 'bg-pink' : 'bg-ember';
  const textAccent =
    accent === 'acid' ? 'text-acid' : accent === 'sky' ? 'text-sky' : accent === 'pink' ? 'text-pink' : 'text-ember';

  return (
    <div className="space-y-4">
      {rows.map((r) => (
        <div key={r.cmd}>
          <div className="mb-1.5 flex items-baseline justify-between gap-4">
            <span className={`font-mono text-sm ${r.us ? `font-semibold ${textAccent}` : 'nub-code-fg'}`}>
              {r.cmd}
            </span>
            <span className="nub-code-muted shrink-0 font-mono text-xs tabular-nums">
              {r.ms} {unit}
              {r.label ? `  ·  ${r.label}` : r.ratio ? `  ·  ${r.ratio}× slower` : ''}
            </span>
          </div>
          <div className="nub-code-track h-2.5 overflow-hidden rounded-full">
            <div
              className={`h-full rounded-full ${r.us ? barAccent : 'nub-code-bar-muted'}`}
              style={{ width: `${Math.max((r.ms / max) * 100, 3)}%` }}
            />
          </div>
        </div>
      ))}
    </div>
  );
}
