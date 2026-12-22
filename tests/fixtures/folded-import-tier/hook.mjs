import { register } from "node:module";
register(
  "data:text/javascript,export async function load(url, context, next) { if (url.endsWith('.ts')) process.stderr.write('HOOK ' + url.split('/').pop() + '\\n'); return next(url, context); }",
);
