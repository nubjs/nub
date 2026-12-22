import { docsMdxComponents } from 'darjeeling/components';
import { Bench } from './bench';
import { CompatTable } from './compat-table';
import { PmSupport } from './pm-support-table';
import { ShimDemo } from './shim-demo';
import { TypesSetup } from './types-setup';

export const mdxComponents = docsMdxComponents({
  Bench,
  CompatTable,
  PmSupport,
  ShimDemo,
  TypesSetup,
});
