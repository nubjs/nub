import path from 'node:path';
import { pathToFileURL } from 'node:url';
import type { Connect, Plugin } from 'vite';

/** Answers addresses with their Vercel function under `vite dev` and `vite preview`, as vercel.json does once deployed. */
export function functions(byPath: Record<string, string>): Plugin {
  const middleware = (root: string): Connect.NextHandleFunction => async (req, res, next) => {
    const url = new URL(req.originalUrl ?? req.url ?? '/', 'http://localhost');
    const file = byPath[url.pathname];
    if (!file) return next();
    try {
      const { GET } = (await import(pathToFileURL(path.join(root, file)).href)) as { GET(request: Request): Response | Promise<Response> };
      const response = await GET(new Request(url));
      res.statusCode = response.status;
      response.headers.forEach((value, name) => res.setHeader(name, value));
      res.end(Buffer.from(await response.arrayBuffer()));
    } catch (error) {
      next(error);
    }
  };
  return {
    name: 'nub:functions',
    configureServer: (server) => void server.middlewares.use(middleware(server.config.root)),
    configurePreviewServer: (server) => void server.middlewares.use(middleware(server.config.root)),
  };
}
