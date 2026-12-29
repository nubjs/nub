// The hook thread's half of `resolveOnHookThread` in resolve.mjs. An error comes back
// inside the URL, since one thrown here reaches the main thread without its `url`.
const REQUEST = 'module-graph:';

export async function resolve(request, context, next) {
  if (!request.startsWith(REQUEST)) return next(request, context);
  const [specifier, parentURL] = JSON.parse(decodeURIComponent(request.slice(REQUEST.length)));
  try {
    return await next(specifier, { ...context, parentURL });
  } catch ({ message, code, url: missing }) {
    const failure = encodeURIComponent(JSON.stringify({ message, code, missing }));
    return { url: REQUEST + failure, shortCircuit: true };
  }
}
