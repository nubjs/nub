// An enum, which Node's type stripping refuses.
enum Greeting {
  Hello = "hello from a TypeScript hook",
}
export async function resolve(specifier: string, context: object, next: Function) {
  return specifier === "virtual:greeting" ? { url: specifier, shortCircuit: true } : next(specifier, context);
}
export async function load(url: string, context: object, next: Function) {
  return url === "virtual:greeting"
    ? { format: "module", source: `export default ${JSON.stringify(Greeting.Hello)};`, shortCircuit: true }
    : next(url, context);
}
