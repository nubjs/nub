import { Link } from 'darjeeling/components';

export function Brand() {
  return (
    <Link href="/" className="nub-brand" aria-label="Nub home">
      nub<span className="text-ember">.</span>
    </Link>
  );
}
