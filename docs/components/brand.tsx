import { ORIGIN } from '@/lib/nav';

export function Brand() {
  return (
    <a href={ORIGIN} className="nub-brand" aria-label="Nub home">
      nub<span className="text-ember">.</span>
    </a>
  );
}
