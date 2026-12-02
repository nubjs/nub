import { Link } from 'darjeeling/components';

export function Brand() {
  return (
    <Link href="/docs" className="nub-brand" aria-label="Nub docs">
      nub<span className="text-ember">.</span>
    </Link>
  );
}
